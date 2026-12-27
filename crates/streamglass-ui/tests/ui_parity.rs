//! Public-API parity checks for `streamglass-ui` (Rust + GPUI migration, Step 3).
//!
//! Everything here runs against pure models, the [`AppStore`], the in-memory [`MockBridge`] and the
//! window/overlay/menu helpers. No GPUI display context, window, keychain, proxy or real capture is
//! needed: all payloads are synthetic.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use gpui_kit::{Menu, MenuItem};
use serde_json::{Map, Value, json};
use streamglass_core::{
    CaptureRecord, GateResolution, HttpMessage, PendingGate, Rule, RuleFolder, RuleImportSummary,
    Settings, SettingsUpdate, SseEvent, SseStatus, TimingBreakdown,
};
use streamglass_ui::actions::{self, ShortcutGroup};
use streamglass_ui::bridge::{
    BRIDGE_OPERATIONS, BridgeError, EngineSnapshot, ExportKind, RuleKind, SettingsSection,
    SetupPage, ToolId, UiEvent, UtilityWindowRoute, parse_codec_decode, synthetic_row,
    ui_event_channel,
};
use streamglass_ui::editors::{BodyMode as GateBodyMode, DecodedBody};
use streamglass_ui::editors::{
    DropZone, FolderCheckState, GateAction, GateDraft, PausedModel, Placement, RuleEditorMode,
    RuleEditorModel, RuleRowItem, SaveOutcome, TreeItemKind, TreeRef, apply_placement,
    cascade_folder_enabled, delete_folder_lifting, drop_placement, duplicate_rule,
    filter_rule_tree, folder_descendants, move_to_folder, new_rule, reorder_item, rule_rows,
    serialize_rule_bundle, validate_rule_draft,
};
use streamglass_ui::inspector::json_format::{self, PAGE_CHARS, PAGE_LINES};
use streamglass_ui::inspector::sse_view;
use streamglass_ui::inspector::waterfall::{self, SegmentKey};
use streamglass_ui::inspector::{
    BodyMode, INSPECTOR_CONTEXT, PreparedJson, RequestStructure, TimingWaterfall,
};
use streamglass_ui::menu::{MenuState, MenuWindowRole, build_native_menus};
use streamglass_ui::overlays::command_palette::{
    PaletteContext, RECENT_LIMIT, build_commands, filter_commands, fuzzy_score, push_recent,
    tool_command_id,
};
use streamglass_ui::overlays::{onboarding, security_prompts, walkthrough};
use streamglass_ui::prefs::{
    self, ColumnId, FavoriteKind, InspectorPosition, LOCAL_STORAGE_KEYS, PreferencesStore,
    UiPreferences, ZoomChange, clamp_column_width, load_preferences, save_preferences,
};
use streamglass_ui::state::{
    ActiveOverlay, AppStore, InspectorTab, NavKey, SelectionInput, SortDirection, TableSelection,
    WindowKey, WindowOpenDecision, WindowRegistry, sort_rows,
};
use streamglass_ui::theme::{MAX_OPEN_WINDOWS, StreamglassPalette, ThemeMode, WindowKind, metrics};
use streamglass_ui::windows::compare_diff::{
    CompareOptions, CompareSection, EventKey, compare_captures, diff_files, run_comparison,
};
use streamglass_ui::windows::connect_device::qr_matrix;
use streamglass_ui::windows::settings_window::{DraftHydration, PORT_ERROR, SettingsDraft};
use streamglass_ui::windows::tools_window::{TOOL_GROUPS, matching_groups};
use streamglass_ui::windows::unified_patch;
use streamglass_ui::workbench::traffic_table::{
    build_curl, click_input, context_menu_input, curl_toast, drag_width, drop_after, escape_input,
    join_curl_commands, row_alt, shell_quote, table_content_width,
};
use streamglass_ui::{EVENT_PUMP_INTERVAL, MockBridge, UiBackendBridge};

// ---------------------------------------------------------------------------
// Synthetic fixtures
// ---------------------------------------------------------------------------

fn ids(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn scratch_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let dir = std::env::temp_dir().join(format!(
        "streamglass-ui-parity-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn store_with_rows(rows: &[(&str, &str, &str, f64)]) -> AppStore {
    let mut store = AppStore::default();
    let mut snapshot = EngineSnapshot::default();
    std::sync::Arc::make_mut(&mut snapshot.settings).proxy_running = true;
    snapshot.records = streamglass_ui::shared_rows(
        rows.iter()
            .map(|(id, method, url, at)| synthetic_row(id, method, url, *at)),
    );
    store.apply_snapshot(snapshot);
    store
}

fn gate(token: &str, record: &str, stage: &str, paused_at: i64, value: Value) -> PendingGate {
    PendingGate {
        token: token.into(),
        record_id: record.into(),
        stage: stage.into(),
        value,
        url: Some("https://api.example.test/v1/items?q=1".into()),
        method: Some("POST".into()),
        matched_rules: Vec::new(),
        paused_at: Some(paused_at),
    }
}

fn request_gate(token: &str, paused_at: i64) -> PendingGate {
    gate(
        token,
        &format!("rec-{token}"),
        "request",
        paused_at,
        json!({"url": "https://api.example.test/v1/items", "method": "POST", "headers": [["Accept", "*/*"]], "body": "{\"a\":1}"}),
    )
}

fn row_in_state(id: &str, state: &str, error: Option<&str>) -> streamglass_core::StateRow {
    let mut row = synthetic_row(id, "POST", "https://api.example.test/v1/items", 1.0);
    row.state = state.into();
    row.error = error.map(str::to_string);
    row
}

fn rule(id: &str, folder: Option<&str>, order: Option<f64>) -> Rule {
    Rule {
        id: id.into(),
        pattern: format!("*example.com/{id}"),
        method: "*".into(),
        stages: vec!["request".into()],
        script: None,
        breakpoint: Some(true),
        enabled: Some(true),
        order,
        folder_id: folder.map(Into::into),
        extra: Map::new(),
    }
}

fn folder(id: &str, parent: Option<&str>, order: Option<f64>) -> RuleFolder {
    RuleFolder {
        id: id.into(),
        name: id.to_uppercase(),
        kind: "breakpoints".into(),
        parent_id: parent.map(Into::into),
        enabled: None,
        expanded: None,
        order,
    }
}

fn row_labels(rows: &[streamglass_ui::editors::RuleRow]) -> Vec<String> {
    rows.iter()
        .map(|r| {
            format!(
                "{}{}:{}",
                "  ".repeat(r.depth),
                if r.kind() == TreeItemKind::Folder {
                    "F"
                } else {
                    "R"
                },
                r.id
            )
        })
        .collect()
}

fn mock_with_rules(rules: Vec<Rule>, folders: Vec<RuleFolder>, revision: u64) -> MockBridge {
    MockBridge::new(std::env::temp_dir().join("streamglass-ui-parity-rules")).with_snapshot(
        EngineSnapshot {
            rules: std::sync::Arc::new(rules),
            folders: std::sync::Arc::new(folders),
            rules_revision: revision,
            ..EngineSnapshot::default()
        },
    )
}

fn sse_event(data: &str, sequence: u64) -> SseEvent {
    serde_json::from_value(json!({"data": data, "sequence": sequence, "forwarded": true}))
        .expect("synthetic SSE event")
}

fn read_sources(dir: &str) -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(dir);
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&root).expect("source dir") {
        let path = entry.expect("dir entry").path();
        if path.extension().is_some_and(|e| e == "rs") {
            out.push((
                path.display().to_string(),
                std::fs::read_to_string(&path).expect("source file"),
            ));
        }
    }
    out
}

// ===========================================================================
// 1. Inspector: read-only invariant, 5 tabs, BodyMode, structure, waterfall, JSON, SSE
// ===========================================================================

#[test]
fn inspector_has_exactly_five_tabs_in_menu_order() {
    let labels: Vec<_> = InspectorTab::ALL.iter().map(|t| t.label()).collect();
    assert_eq!(
        labels,
        ["Overview", "Request", "Response", "Events", "Console"]
    );
    let menu_ids: Vec<_> = InspectorTab::ALL.iter().map(|t| t.menu_id()).collect();
    assert_eq!(
        menu_ids,
        ["overview", "request", "response", "events", "console"]
    );
    assert_eq!(InspectorTab::default(), InspectorTab::Overview);
    assert_eq!(INSPECTOR_CONTEXT, "StreamglassInspector");
}

#[test]
fn inspector_body_mode_defaults_to_structured_and_gate_editor_defaults_to_raw() {
    assert_eq!(BodyMode::default(), BodyMode::Structured);
    assert_ne!(BodyMode::Structured, BodyMode::Raw);
    // The editable Breakpoints window has its own Raw/Decoded switch, separate from the inspector.
    assert_eq!(GateBodyMode::default(), GateBodyMode::Raw);
}

#[test]
fn inspector_sources_never_call_rule_gate_or_traffic_tool_mutations() {
    let forbidden = [
        ".save_rules(",
        ".rules_import(",
        ".rules_create_folder(",
        ".rules_update_folder(",
        ".rules_delete_folder(",
        ".resolve_gate(",
        ".save_traffic_tools(",
        ".save_scenarios(",
        ".save_codecs(",
        ".save_productivity(",
        ".replay(",
        ".repeat_start(",
        ".delete_records(",
        ".clear_captures(",
        ".pin_record(",
        ".annotate_record(",
    ];
    let mut readonly_panes = 0;
    for (path, source) in read_sources("inspector") {
        for needle in forbidden {
            assert!(
                !source.contains(needle),
                "{path} must stay read-only but calls {needle}"
            );
        }
        readonly_panes += source.matches("readonly(true)").count();
    }
    assert!(
        readonly_panes > 0,
        "inspector code panes must be mounted with .readonly(true)"
    );
}

#[test]
fn breakpoint_and_script_editing_lives_only_in_editor_windows() {
    // Only the editors module (plus the Tools window for traffic rules) persists rules.
    for dir in ["inspector", "workbench", "overlays"] {
        for (path, source) in read_sources(dir) {
            assert!(
                !source.contains(".save_rules("),
                "{path} must not edit breakpoint/script rules"
            );
        }
    }
    assert_eq!(
        RuleEditorMode::Breakpoints.window_kind(),
        WindowKind::Breakpoints
    );
    assert_eq!(RuleEditorMode::Scripts.window_kind(), WindowKind::Scripts);
}

#[test]
fn prepared_json_formats_with_two_space_indent_and_is_lossless() {
    let PreparedJson { text, is_json } = json_format::prepare_json(r#"{"a":[1,2],"b":{}}"#);
    assert!(is_json);
    assert_eq!(text, "{\n  \"a\": [\n    1,\n    2\n  ],\n  \"b\": {}\n}");

    // Numbers keep every source digit: big ints, trailing zeros, exponent casing, escapes.
    let source = r#"{"id":12345678901234567890,"price":1.10,"exp":1E+3,"neg":-0.0,"s":"\u00e9\n"}"#;
    let prepared = json_format::prepare_json(source);
    assert!(prepared.is_json);
    for token in [
        "12345678901234567890",
        "1.10",
        "1E+3",
        "-0.0",
        r#""\u00e9\n""#,
    ] {
        assert!(
            prepared.text.contains(token),
            "lost token {token}: {}",
            prepared.text
        );
    }
    let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    assert_eq!(
        squash(&prepared.text),
        squash(source),
        "formatting only adds whitespace"
    );
    assert_eq!(
        json_format::prepare_json(&prepared.text),
        prepared,
        "formatting is idempotent"
    );
}

#[test]
fn prepared_json_passes_invalid_and_empty_bodies_through() {
    let invalid = json_format::prepare_json("{not json");
    assert_eq!(
        invalid,
        PreparedJson {
            text: "{not json".into(),
            is_json: false
        }
    );
    let empty = json_format::prepare_json("");
    assert_eq!(
        (empty.text.as_str(), empty.is_json),
        (json_format::NO_BODY, false)
    );
    assert_eq!(
        json_format::prepare_optional(None).text,
        json_format::NO_BODY
    );
    let streamed = json_format::viewer_document(Some("{}"), true, false);
    assert_eq!(streamed.text, json_format::BODY_UNAVAILABLE);
    let preserved = json_format::viewer_document(Some("{\"a\":1}"), false, true);
    assert_eq!(
        preserved.text, "{\"a\":1}",
        "preserve_formatting keeps the original bytes"
    );
    assert!(preserved.is_json);
}

#[test]
fn large_bodies_page_by_chars_or_lines() {
    assert_eq!((PAGE_CHARS, PAGE_LINES), (65_536, 200));
    let text: String = (0..1000).map(|i| format!("line {i}\n")).collect();
    let first = json_format::json_page(&text, 0);
    assert_eq!(first.text(&text).matches('\n').count(), PAGE_LINES);
    assert!(first.has_next);
    let second = json_format::json_page(&text, first.end);
    assert_eq!(second.start, first.end);
    let tail = json_format::json_page("short", 0);
    assert!(!tail.has_next);
    assert_eq!(tail.text("short"), "short");
}

#[test]
fn request_structure_parses_query_cookies_and_form_bodies() {
    let request = HttpMessage {
        headers: vec![
            (
                "Content-Type".into(),
                "application/x-www-form-urlencoded; charset=utf-8".into(),
            ),
            ("Cookie".into(), "session=abc; theme=dark".into()),
        ],
        body: "name=Jane+Doe&city=Jakarta".into(),
        ..HttpMessage::default()
    };
    let structure = streamglass_ui::inspector::http_structure::request_structure(
        &request,
        "https://api.example.test/search?q=hello&page=2",
    );
    assert!(structure.has_structure());
    let query: Vec<_> = structure
        .query
        .iter()
        .map(|p| (p.name.as_str(), p.value.as_str()))
        .collect();
    assert_eq!(query, [("q", "hello"), ("page", "2")]);
    assert_eq!(structure.cookies.len(), 2);
    assert_eq!(structure.cookies[0].name, "session");
    assert_eq!(structure.form.len(), 2);
    assert!(structure.parts.is_empty());

    let plain = streamglass_ui::inspector::http_structure::request_structure(
        &HttpMessage::default(),
        "https://api.example.test/",
    );
    assert_eq!(plain, RequestStructure::default());
    assert!(
        !plain.has_structure(),
        "no Structured/Raw toggle without query, form or parts"
    );
}

#[test]
fn timing_waterfall_segments_are_proportional_and_skip_invalid_values() {
    let timings = TimingBreakdown {
        connect_ms: Some(10.0),
        tls_ms: Some(20.0),
        server_ms: Some(40.0),
        download_ms: Some(30.0),
        request_ms: Some(-5.0),
        paused_ms: Some(f64::NAN),
        ..TimingBreakdown::default()
    };
    let segments = waterfall::waterfall_segments(Some(&timings));
    let keys: Vec<_> = segments.iter().map(|s| s.key).collect();
    assert_eq!(
        keys,
        [
            SegmentKey::Connect,
            SegmentKey::Tls,
            SegmentKey::Server,
            SegmentKey::Download
        ]
    );
    let offsets: Vec<_> = segments
        .iter()
        .map(|s| s.offset_pct.round() as i64)
        .collect();
    let widths: Vec<_> = segments
        .iter()
        .map(|s| s.width_pct.round() as i64)
        .collect();
    assert_eq!(
        (offsets, widths),
        (vec![0, 10, 30, 70], vec![10, 20, 40, 30])
    );
    assert_eq!(waterfall::total_ms(&segments), 100.0);
    assert_eq!(
        waterfall::waterfall_summary(&segments),
        "Total 100.00 ms: Connect 10.00 ms, TLS 20.00 ms, Server wait 40.00 ms, Download 30.00 ms"
    );
    assert!(waterfall::waterfall_segments(None).is_empty());
    assert_eq!(waterfall::format_ms(1500.0), "1.50 s");
    assert_eq!(
        SegmentKey::ALL.map(|k| k.field()),
        [
            "connectMs",
            "tlsMs",
            "requestMs",
            "serverMs",
            "downloadMs",
            "pausedMs"
        ]
    );
    assert!(TimingWaterfall::new(None).is_empty());
}

#[test]
fn sse_pagination_matches_the_renderer_constants() {
    assert_eq!(sse_view::PAGE, 500, "SSE PAGE parity");
    assert_eq!(sse_view::group_thousands(12_345), "12,345");
    assert_eq!(sse_view::group_thousands(999), "999");

    let long = sse_event(&"x".repeat(700), 1);
    let preview = sse_view::row_preview(&long);
    assert_eq!(preview.chars().count(), sse_view::ROW_PREVIEW + 1);
    assert!(preview.ends_with('…'));
    assert_eq!(sse_view::row_preview(&sse_event("short", 2)), "short");
    assert_eq!(sse_view::delivery(&long), "Forwarded");

    let (label, _, description) = sse_view::status_info(SseStatus::ServerClosed);
    assert_eq!(label, "Finished by server");
    assert!(!description.is_empty());
    assert_eq!(
        sse_view::status_info(SseStatus::StreamReset).0,
        "Stream reset"
    );
}

// ===========================================================================
// 2. Traffic table: columns, resize, reorder, sort, ID selection, cURL
// ===========================================================================

#[test]
fn default_columns_and_widths_match_the_electron_defaults() {
    let defaults = UiPreferences::default();
    let names: Vec<_> = defaults.columns.iter().map(|c| c.as_str()).collect();
    assert_eq!(
        names,
        [
            "method", "request", "status", "time", "ssl", "device", "fields"
        ]
    );
    assert_eq!(ColumnId::ALL.len(), 15);
    assert_eq!(ColumnId::parse("id"), Some(ColumnId::Id));
    assert_eq!(ColumnId::Id.label(), "#");
    assert_eq!(
        ColumnId::DEFAULT_VISIBLE.map(|c| c.as_str()),
        [
            "method", "request", "status", "time", "ssl", "device", "fields"
        ]
    );
    assert_eq!(ColumnId::Status.default_width(), Some(56));
    assert_eq!(ColumnId::parse("serverTime"), Some(ColumnId::ServerTime));
    assert_eq!(ColumnId::parse("nope"), None);
}

#[test]
fn column_resize_clamps_to_48_900() {
    assert_eq!(
        (metrics::COLUMN_WIDTH_MIN, metrics::COLUMN_WIDTH_MAX),
        (48, 900)
    );
    assert_eq!(clamp_column_width(5.0), 48);
    assert_eq!(clamp_column_width(5_000.0), 900);
    assert_eq!(clamp_column_width(123.0), 123);
    assert_eq!(drag_width(100.0, 0.0, -500.0), 48);
    assert_eq!(drag_width(100.0, 0.0, 5_000.0), 900);
    assert_eq!(drag_width(100.0, 10.0, 60.0), 150);

    let mut store = AppStore::default();
    assert_eq!(store.resize_column(ColumnId::Method, 10.0), 48);
    assert_eq!(store.resize_column(ColumnId::Method, 5_000.0), 900);
    assert_eq!(store.prefs.column_widths.get(&ColumnId::Method), Some(&900));
    let after_nudge = store.nudge_column(ColumnId::Method, -10);
    assert_eq!(after_nudge, 890, "±10 keyboard nudge");
    store.reset_column(ColumnId::Method);
    assert!(
        !store.prefs.column_widths.contains_key(&ColumnId::Method),
        "double-click resets to default"
    );
}

#[test]
fn request_column_fills_the_remaining_width_with_a_320_floor() {
    let store = AppStore::default();
    let wide = store.column_config(Some(1200.0));
    let fixed: f32 = wide
        .iter()
        .filter(|c| c.id != ColumnId::Request)
        .map(|c| c.width)
        .sum();
    let request = wide
        .iter()
        .find(|c| c.id == ColumnId::Request)
        .expect("request column");
    let expected = (1200.0 - fixed).max(metrics::REQUEST_COLUMN_MIN);
    assert!(
        (request.width - expected).abs() < 0.01,
        "{} vs {expected}",
        request.width
    );
    let narrow = store.column_config(Some(400.0));
    let request = narrow
        .iter()
        .find(|c| c.id == ColumnId::Request)
        .expect("request column");
    assert_eq!(request.width, metrics::REQUEST_COLUMN_MIN);
    let total: f32 = narrow.iter().map(|c| c.width).sum();
    assert!((table_content_width(&narrow) - total).abs() < 0.01);
}

#[test]
fn column_reorder_toggle_and_header_drop_side() {
    let mut store = AppStore::default();
    assert!(store.move_column(ColumnId::Fields, ColumnId::Method, false));
    let names: Vec<_> = store.prefs.columns.iter().map(|c| c.as_str()).collect();
    assert_eq!(
        names,
        [
            "fields", "method", "request", "status", "time", "ssl", "device"
        ]
    );
    assert!(
        store.move_column_by(ColumnId::Fields, 1),
        "Alt+→ moves one slot right"
    );
    assert_eq!(store.prefs.columns[1], ColumnId::Fields);
    assert!(
        !store.move_column(ColumnId::Method, ColumnId::Method, true),
        "self-drop refused"
    );
    assert!(
        !store.move_column(ColumnId::Method, ColumnId::Duration, true),
        "hidden target refused"
    );

    let columns = [ColumnId::Method, ColumnId::Request, ColumnId::Time];
    assert!(
        drop_after(&columns, ColumnId::Method, ColumnId::Time),
        "moving right lands after the target"
    );
    assert!(
        !drop_after(&columns, ColumnId::Time, ColumnId::Method),
        "moving left lands before it"
    );

    assert!(store.toggle_column(ColumnId::Duration));
    assert_eq!(store.prefs.columns.last(), Some(&ColumnId::Duration));
    store.prefs.columns = vec![ColumnId::Method];
    assert!(
        !store.toggle_column(ColumnId::Method),
        "the last visible column cannot be removed"
    );
}

#[test]
fn sorting_is_stable_with_missing_values_last_and_no_unsorted_state() {
    let mut a = synthetic_row("r1", "GET", "https://a.test/1", 1.0);
    let mut b = synthetic_row("r2", "POST", "https://a.test/2", 2.0);
    let mut c = synthetic_row("r3", "GET", "https://a.test/3", 3.0);
    let mut d = synthetic_row("r4", "POST", "https://a.test/4", 4.0);
    for row in [&mut a, &mut b, &mut c, &mut d] {
        row.status_code = Some(200);
    }
    let order = |direction| {
        let mut rows = vec![&a, &b, &c, &d];
        sort_rows(&mut rows, ColumnId::Method, direction);
        rows.iter().map(|r| r.id.clone()).collect::<Vec<_>>()
    };
    assert_eq!(
        order(SortDirection::Asc),
        ids(&["r1", "r3", "r2", "r4"]),
        "equal keys keep engine order"
    );
    assert_eq!(
        order(SortDirection::Desc),
        ids(&["r2", "r4", "r1", "r3"]),
        "Desc is stable too"
    );

    let mut missing = synthetic_row("m", "GET", "https://a.test/m", 5.0);
    missing.status_code = None;
    for direction in [SortDirection::Asc, SortDirection::Desc] {
        let mut rows = vec![&missing, &a, &b];
        sort_rows(&mut rows, ColumnId::Status, direction);
        assert_eq!(
            rows.last().map(|r| r.id.as_str()),
            Some("m"),
            "missing values sort last for {direction:?}"
        );
    }

    let mut store = AppStore::default();
    store.sort_by(ColumnId::Method);
    assert_eq!(store.sort.map(|s| s.direction), Some(SortDirection::Asc));
    store.sort_by(ColumnId::Method);
    assert_eq!(store.sort.map(|s| s.direction), Some(SortDirection::Desc));
    store.sort_by(ColumnId::Method);
    assert_eq!(
        store.sort.map(|s| s.direction),
        Some(SortDirection::Asc),
        "no unsorted state"
    );
}

#[test]
fn id_based_range_toggle_and_keyboard_selection() {
    let ordered = ids(&["a", "b", "c", "d", "e"]);
    let mut selection = TableSelection::default();
    assert!(selection.apply(
        &ordered,
        SelectionInput::Click {
            id: "c".into(),
            shift: false,
            toggle: false
        }
    ));
    assert_eq!(
        (
            selection.focused_id.as_deref(),
            selection.anchor_id.as_deref()
        ),
        (Some("c"), Some("c"))
    );
    assert_eq!(
        selection.bulk_count(),
        0,
        "single selection is not a bulk selection"
    );

    selection.apply(
        &ordered,
        SelectionInput::Click {
            id: "e".into(),
            shift: true,
            toggle: false,
        },
    );
    let expected: HashSet<String> = ids(&["c", "d", "e"]).into_iter().collect();
    assert_eq!(
        selection.selected_ids, expected,
        "shift selects the range from the anchor"
    );
    assert_eq!(selection.bulk_count(), 3);
    assert_eq!(selection.targets(&ordered), ids(&["c", "d", "e"]));

    selection.apply(
        &ordered,
        SelectionInput::Click {
            id: "d".into(),
            shift: false,
            toggle: true,
        },
    );
    assert!(
        !selection.selected_ids.contains("d"),
        "⌘-click toggles a row off"
    );
    assert_eq!(selection.bulk_count(), 2);
    assert_eq!(
        context_menu_input(&selection, "c"),
        None,
        "right-click inside a multi-selection keeps it"
    );
    assert_eq!(
        context_menu_input(&selection, "a"),
        Some(SelectionInput::Only("a".into()))
    );

    assert_eq!(escape_input(&selection), SelectionInput::ClearMulti);
    selection.apply(&ordered, escape_input(&selection));
    assert_eq!(selection.selected_ids.len(), 1);
    assert_eq!(
        escape_input(&selection),
        SelectionInput::None,
        "second Esc deselects"
    );

    selection.apply(&ordered, SelectionInput::SelectAll);
    assert_eq!(selection.selected_ids.len(), 5);
    selection.apply(&ordered, SelectionInput::None);
    assert_eq!(selection, TableSelection::default());

    assert!(selection.apply(
        &ordered,
        SelectionInput::Key {
            key: NavKey::End,
            extend: false
        }
    ));
    assert_eq!(selection.focused_id.as_deref(), Some("e"));
    selection.apply(
        &ordered,
        SelectionInput::Key {
            key: NavKey::Up,
            extend: true,
        },
    );
    selection.apply(
        &ordered,
        SelectionInput::Key {
            key: NavKey::Up,
            extend: true,
        },
    );
    let expected: HashSet<String> = ids(&["c", "d", "e"]).into_iter().collect();
    assert_eq!(
        selection.selected_ids, expected,
        "Shift+↑ extends from the anchor"
    );
}

#[test]
fn selection_follows_record_ids_across_snapshots() {
    let mut store = store_with_rows(&[
        ("a", "GET", "https://x.test/a", 3.0),
        ("b", "GET", "https://x.test/b", 2.0),
        ("c", "GET", "https://x.test/c", 1.0),
    ]);
    assert!(
        store.incoming_ids.is_empty(),
        "first snapshot flashes nothing"
    );
    store.update_table_selection(SelectionInput::Only("b".into()));
    store.update_table_selection(SelectionInput::Click {
        id: "c".into(),
        shift: true,
        toggle: false,
    });
    assert_eq!(store.selection.selected_ids.len(), 2);

    // A new row arrives at the top: positions shift, IDs do not.
    let mut next = store.snapshot.clone();
    std::sync::Arc::make_mut(&mut next.records).insert(
        0,
        std::sync::Arc::new(synthetic_row("z", "GET", "https://x.test/z", 4.0)),
    );
    store.apply_snapshot(next);
    assert_eq!(store.selection.focused_id.as_deref(), Some("c"));
    assert_eq!(store.selection.selected_ids.len(), 2);
    assert_eq!(store.incoming_ids, HashSet::from(["z".to_string()]));
    assert_eq!(store.visible_ids(), ids(&["z", "a", "b", "c"]));

    // A record vanishing from the engine is pruned from the selection.
    let mut pruned = store.snapshot.clone();
    std::sync::Arc::make_mut(&mut pruned.records).retain(|r| r.id != "c");
    store.apply_snapshot(pruned);
    assert_eq!(store.selection.focused_id, None);
    assert!(!store.selection.selected_ids.contains("c"));
}

#[test]
fn delete_hides_rows_with_undo_and_commits_on_the_next_delete() {
    let mut store = store_with_rows(&[
        ("a", "GET", "https://x.test/a", 3.0),
        ("b", "GET", "https://x.test/b", 2.0),
        ("c", "GET", "https://x.test/c", 1.0),
    ]);
    store.update_table_selection(SelectionInput::Only("b".into()));
    assert_eq!(store.request_delete(ids(&["b"])), None);
    assert_eq!(store.visible_ids(), ids(&["a", "c"]));
    assert_eq!(
        store.selection.focused_id.as_deref(),
        Some("c"),
        "focus moves to the next row"
    );
    assert_eq!(store.toasts.len(), 1);
    assert_eq!(store.toasts[0].toast.message, "Request deleted");
    assert_eq!(store.toasts[0].toast.action.as_deref(), Some("Undo"));
    assert!(store.undo_delete());
    assert_eq!(store.visible_ids(), ids(&["a", "b", "c"]));
    assert!(store.toasts.is_empty());

    assert_eq!(store.request_delete(ids(&["a"])), None);
    assert_eq!(
        store.request_delete(ids(&["b"])),
        Some(ids(&["a"])),
        "the earlier delete is committed to the engine"
    );
    assert_eq!(store.commit_pending_delete(), Some(ids(&["b"])));
}

#[test]
fn curl_builder_quotes_and_omits_get_flag() {
    assert_eq!(shell_quote("it's"), "'it'\\''s'");
    assert_eq!(
        build_curl("get", "https://api.example.test/v1", &[], None),
        "curl \\\n  'https://api.example.test/v1'"
    );
    let post = build_curl(
        "post",
        "https://api.example.test/v1",
        &[("Content-Type".into(), "application/json".into())],
        Some("{\"a\":\"it's\"}"),
    );
    assert_eq!(
        post,
        "curl \\\n  -X 'POST' \\\n  'https://api.example.test/v1' \\\n  -H 'Content-Type: application/json' \\\n  --data-raw '{\"a\":\"it'\\''s\"}'"
    );
    assert!(
        build_curl("GET", "https://api.example.test/v1", &[], Some("x")).contains("-X 'GET'"),
        "GET with a body keeps -X"
    );
    assert_eq!(
        join_curl_commands(&["curl a\n".into(), "curl b".into()]),
        "curl a\n\ncurl b"
    );
    assert_eq!(curl_toast(1), "Copied cURL command");
    assert_eq!(curl_toast(3), "Copied 3 cURL commands");
    assert!(!row_alt(2, 3));
    assert!(
        row_alt(1, 3),
        "striping counts from the newest end so appended rows do not restripe"
    );
    let _ = click_input; // re-exported for the table; exercised through SelectionInput above
}

// ===========================================================================
// 3. Breakpoint PausedModel: drafts, stage edits, close guard
// ===========================================================================

#[test]
fn paused_drafts_survive_gate_switches_and_disconnects() {
    let a = request_gate("a", 10);
    let b = request_gate("b", 20);
    let mut model = PausedModel::new(None);
    model.apply_snapshot(
        &[a.clone(), b.clone()],
        &[
            row_in_state("rec-a", "paused", None),
            row_in_state("rec-b", "paused", None),
        ],
        30,
    );
    assert_eq!(model.selected.as_deref(), Some("a"), "oldest pause first");
    assert_eq!(model.summary(), "2 paused");

    assert!(model.update_draft("a", |d| d.url = "https://edited.example.test/".into()));
    model.select("b");
    model.select("a");
    assert_eq!(
        model.draft("a").expect("draft").url,
        "https://edited.example.test/",
        "draft survives gate switches"
    );
    assert!(model.draft("a").expect("draft").is_dirty(&a));

    // The connection of `a` is cut while paused: the draft is kept, read-only, until dismissed.
    model.apply_snapshot(
        std::slice::from_ref(&b),
        &[
            row_in_state("rec-a", "error", Some("Client disconnected")),
            row_in_state("rec-b", "paused", None),
        ],
        5_010,
    );
    assert_eq!(model.lost.len(), 1);
    assert_eq!(model.lost[0].paused_ms, 5_000);
    assert_eq!(model.summary(), "1 paused · 1 disconnected");
    assert_eq!(model.selected.as_deref(), Some("a"));
    assert_eq!(
        model.draft("a").expect("draft").url,
        "https://edited.example.test/"
    );
    assert!(
        !model.update_draft("a", |d| d.url = "ignored".into()),
        "disconnected drafts are read-only"
    );
    assert!(!model.reset_draft("a"));

    let bridge = MockBridge::new(scratch_dir("paused-disconnect")).with_snapshot(EngineSnapshot {
        pending: vec![b.clone()],
        ..EngineSnapshot::default()
    });
    model
        .resolve(&bridge, GateAction::Continue)
        .expect("no-op for a disconnected gate");
    assert!(
        !bridge.calls().iter().any(|c| c == "resolve_gate"),
        "nothing is sent for a disconnected gate"
    );

    model.dismiss("a");
    assert!(model.lost.is_empty());
    assert!(model.draft("a").is_none());
    assert_eq!(model.selected.as_deref(), Some("b"));
}

#[test]
fn paused_stage_edits_build_validated_resolutions() {
    // Request stage: method + headers edits keep an unchanged body byte-for-byte.
    let request = request_gate("a", 10);
    let mut draft = GateDraft::for_gate(&request);
    assert_eq!(
        (draft.method.as_str(), draft.url.as_str()),
        ("POST", "https://api.example.test/v1/items")
    );
    draft.method = "PUT".into();
    draft.headers = "[[\"X-Test\", \"1\"]]".into();
    assert!(draft.is_dirty(&request));
    let GateResolution::Continue {
        value: Some(value),
        decoded: None,
        ..
    } = draft
        .continue_resolution(&request)
        .expect("valid request edit")
    else {
        panic!("expected Continue")
    };
    assert_eq!(value["method"], "PUT");
    assert_eq!(value["headers"], json!([["X-Test", "1"]]));
    assert_eq!(value["body"], "{\"a\":1}");
    draft.headers = "{}".into();
    assert!(
        draft
            .continue_resolution(&request)
            .expect_err("bad headers")
            .starts_with("Headers must be JSON pairs")
    );

    // Response stage: status must be 200..=599 and decoded edits travel with the codec id.
    let response = gate(
        "r",
        "rec-r",
        "response",
        10,
        json!({"statusCode": 200, "headers": [], "body": "raw"}),
    );
    let mut draft = GateDraft::for_gate(&response);
    assert_eq!(draft.status, "200");
    draft.status = "700".into();
    assert!(draft.continue_resolution(&response).is_err());
    draft.status = "404".into();
    draft.decoded = Some(DecodedBody {
        codec_id: "codec-1".into(),
        body: "{}".into(),
        warning: String::new(),
        editable: true,
    });
    draft.decoded_text = "{\"x\":1}".into();
    let GateResolution::Continue {
        value: Some(value),
        decoded: Some(decoded),
        ..
    } = draft
        .continue_resolution(&response)
        .expect("valid response edit")
    else {
        panic!("expected Continue with decoded edit")
    };
    assert_eq!(value["statusCode"], 404);
    assert_eq!(
        (decoded.codec_id.as_str(), decoded.body.as_str()),
        ("codec-1", "{\"x\":1}")
    );

    // Event stage: event/id/retry edits, retry must be a whole number.
    let event = gate(
        "e",
        "rec-e",
        "event",
        10,
        json!({"event": "message", "data": "{\"n\":1}", "id": "7", "retry": 1000, "sequence": 3}),
    );
    let mut draft = GateDraft::for_gate(&event);
    assert_eq!(
        (
            draft.event.as_str(),
            draft.event_id.as_str(),
            draft.retry.as_str()
        ),
        ("message", "7", "1000")
    );
    draft.event = "update".into();
    draft.event_id = String::new();
    draft.retry = "abc".into();
    assert!(
        draft.continue_resolution(&event).is_err(),
        "non-numeric retry is rejected"
    );
    draft.retry = "2500".into();
    let GateResolution::Continue {
        value: Some(value), ..
    } = draft.continue_resolution(&event).expect("valid event edit")
    else {
        panic!("expected Continue")
    };
    assert_eq!(value["event"], "update");
    assert_eq!(value["retry"], 2500);
    assert!(value.get("id").is_none(), "clearing the id removes it");
}

#[test]
fn paused_resolve_goes_through_the_bridge_and_selects_the_next_gate() {
    let (a, b) = (request_gate("a", 10), request_gate("b", 20));
    let bridge = MockBridge::new(scratch_dir("paused-resolve")).with_snapshot(EngineSnapshot {
        pending: vec![a.clone(), b.clone()],
        ..EngineSnapshot::default()
    });
    let mut model = PausedModel::new(Some("a".into()));
    model.apply_snapshot(&[a.clone(), b.clone()], &[], 30);
    model
        .resolve(&bridge, GateAction::Continue)
        .expect("continue");
    assert_eq!(model.notice, "Traffic continued.");
    assert_eq!(model.selected.as_deref(), Some("b"));
    assert!(bridge.calls().iter().any(|c| c == "resolve_gate"));
    model.resolve(&bridge, GateAction::Drop).expect("drop");
    assert_eq!(model.notice, "Connection dropped.");
    assert!(
        model.auto_close_candidate(),
        "last gate handled here: the window may auto-close"
    );
}

#[test]
fn paused_close_guard_blocks_only_while_traffic_is_held() {
    let (a, b) = (request_gate("a", 10), request_gate("b", 20));
    let mut model = PausedModel::new(None);
    model.apply_snapshot(&[a.clone(), b.clone()], &[], 30);
    assert!(
        !model.can_close_without_prompt(&[a.clone(), b.clone()]),
        "held gates require a prompt"
    );
    assert!(model.can_close_without_prompt(&[]));

    let bridge = MockBridge::new(scratch_dir("paused-close")).with_snapshot(EngineSnapshot {
        pending: vec![a.clone(), b.clone()],
        ..EngineSnapshot::default()
    });
    model
        .resolve(&bridge, GateAction::Continue)
        .expect("continue a");
    assert!(
        !model.can_close_without_prompt(&[a.clone(), b.clone()]),
        "b is still held"
    );
    model.resolve(&bridge, GateAction::Drop).expect("drop b");
    assert!(
        model.can_close_without_prompt(&[a, b]),
        "gates resolved here no longer block closing"
    );
}

#[test]
fn gate_arrivals_open_and_focus_the_breakpoints_window() {
    let mut store = AppStore::default();
    let held = request_gate("tok-1", 10);
    store.apply_event(UiEvent::PendingGatesChanged(vec![held.clone()]));
    let routes = store.take_routes();
    assert_eq!(
        routes,
        vec![UtilityWindowRoute::Paused {
            token: Some("tok-1".into()),
            automatic: true
        }]
    );
    assert_eq!(
        store.windows.decide(&routes[0]),
        WindowOpenDecision::OpenNew { focus: true }
    );

    // Already announced gates do not reopen; a resolved-then-new gate does.
    store.apply_event(UiEvent::PendingGatesChanged(vec![held.clone()]));
    assert!(
        store.take_routes().is_empty(),
        "a dismissed gate stays dismissed"
    );
    store.apply_event(UiEvent::PendingGatesChanged(Vec::new()));
    store.apply_event(UiEvent::PendingGatesChanged(vec![held]));
    assert_eq!(store.take_routes().len(), 1);

    // Pausing capture bypasses rules: nothing auto-opens.
    let mut paused = AppStore::default();
    std::sync::Arc::make_mut(&mut paused.snapshot.settings)
        .settings
        .capture_paused = true;
    paused.apply_event(UiEvent::PendingGatesChanged(vec![request_gate(
        "tok-2", 20,
    )]));
    assert!(paused.take_routes().is_empty());
}

// ===========================================================================
// 4. Rule tree and RuleEditorModel
// ===========================================================================

#[test]
fn rule_tree_nests_folders_first_with_counts_and_check_states() {
    let mut disabled = rule("c", Some("f2"), None);
    disabled.enabled = Some(false);
    let rules = vec![rule("a", None, None), rule("b", Some("f1"), None), disabled];
    let folders = vec![folder("f1", None, None), folder("f2", Some("f1"), None)];
    let rows = rule_rows(&rules, &folders, None);
    assert_eq!(
        row_labels(&rows),
        ["F:f1", "  F:f2", "    R:c", "  R:b", "R:a"]
    );
    match &rows[0].item {
        RuleRowItem::Folder { count, state, .. } => {
            assert_eq!((*count, *state), (2, FolderCheckState::Mixed))
        }
        other => panic!("folder expected, got {other:?}"),
    }
    match &rows[1].item {
        RuleRowItem::Folder { state, .. } => assert_eq!(*state, FolderCheckState::Off),
        other => panic!("folder expected, got {other:?}"),
    }
    assert_eq!(
        filter_rule_tree(&rules, &folders, "  ").len(),
        rows.len(),
        "blank search shows everything"
    );
}

#[test]
fn rule_tree_reorder_move_and_drop_placements() {
    let rules = vec![
        rule("a", None, Some(1.0)),
        rule("b", None, Some(2.0)),
        rule("c", None, Some(3.0)),
    ];
    let no_folders: Vec<RuleFolder> = vec![];
    let down = reorder_item(&rules, &no_folders, &TreeRef::rule("a"), 1).expect("⌥↓");
    assert_eq!(
        down,
        Placement {
            parent_id: None,
            order: 2.5
        }
    );
    assert_eq!(
        reorder_item(&rules, &no_folders, &TreeRef::rule("c"), -1),
        Some(Placement {
            parent_id: None,
            order: 1.5
        })
    );
    assert!(
        reorder_item(&rules, &no_folders, &TreeRef::rule("a"), -1).is_none(),
        "ends are no-ops"
    );
    let (mut moved, mut moved_folders) = (rules.clone(), no_folders.clone());
    apply_placement(&mut moved, &mut moved_folders, &TreeRef::rule("a"), &down);
    assert_eq!(
        row_labels(&rule_rows(&moved, &moved_folders, None)),
        ["R:b", "R:a", "R:c"]
    );

    let rules = vec![
        rule("a", None, Some(1.0)),
        rule("b", None, Some(2.0)),
        rule("x", Some("f1"), Some(5.0)),
    ];
    let folders = vec![
        folder("f1", None, Some(3.0)),
        folder("f2", Some("f1"), Some(10.0)),
    ];
    let before = drop_placement(
        &rules,
        &folders,
        &TreeRef::rule("b"),
        &TreeRef::rule("a"),
        DropZone::Before,
    );
    assert_eq!(
        before,
        Some(Placement {
            parent_id: None,
            order: 0.0
        })
    );
    let inside = drop_placement(
        &rules,
        &folders,
        &TreeRef::rule("a"),
        &TreeRef::folder("f1"),
        DropZone::Inside,
    );
    assert_eq!(
        inside,
        Some(Placement {
            parent_id: Some("f1".into()),
            order: 11.0
        })
    );
    assert!(
        drop_placement(
            &rules,
            &folders,
            &TreeRef::rule("a"),
            &TreeRef::rule("b"),
            DropZone::Inside
        )
        .is_none()
    );
    assert!(
        drop_placement(
            &rules,
            &folders,
            &TreeRef::rule("a"),
            &TreeRef::rule("a"),
            DropZone::After
        )
        .is_none()
    );
    assert!(
        drop_placement(
            &rules,
            &folders,
            &TreeRef::folder("f1"),
            &TreeRef::folder("f2"),
            DropZone::Inside
        )
        .is_none(),
        "a folder cannot move into its own descendant"
    );

    let into = move_to_folder(&rules, &folders, &TreeRef::rule("a"), Some("f1"));
    assert_eq!(
        into,
        Some(Placement {
            parent_id: Some("f1".into()),
            order: 11.0
        })
    );
    let top =
        move_to_folder(&rules, &folders, &TreeRef::rule("x"), None).expect("lift to top level");
    assert_eq!(top.parent_id, None);
}

#[test]
fn rule_tree_cascade_lift_on_delete_and_duplicate() {
    let mut rules = vec![rule("a", Some("f2"), None), rule("b", None, None)];
    let mut folders = vec![folder("f1", None, None), folder("f2", Some("f1"), None)];
    cascade_folder_enabled(&mut rules, &mut folders, "f1", false);
    assert_eq!(
        rules[0].enabled,
        Some(false),
        "disabling a folder cascades to nested rules"
    );
    assert_eq!(rules[1].enabled, Some(true), "…but not to siblings");
    assert!(folders.iter().all(|f| f.enabled == Some(false)));
    assert_eq!(
        folder_descendants(&folders, "f1"),
        HashSet::from(["f2".to_string()])
    );

    let rules = vec![
        rule("a", Some("inner"), None),
        rule("b", Some("outer"), None),
    ];
    let folders = vec![
        folder("outer", None, None),
        folder("inner", Some("outer"), None),
        folder("deep", Some("inner"), None),
    ];
    let (rules, folders) = delete_folder_lifting(&rules, &folders, "inner");
    assert!(folders.iter().all(|f| f.id != "inner"));
    assert_eq!(
        folders
            .iter()
            .find(|f| f.id == "deep")
            .and_then(|f| f.parent_id.as_deref()),
        Some("outer")
    );
    assert!(
        rules
            .iter()
            .all(|r| r.folder_id.as_deref() == Some("outer")),
        "children lift one level, never deleted"
    );
    let (rules, _) = delete_folder_lifting(&rules, &folders, "outer");
    assert!(rules.iter().all(|r| r.folder_id.is_none()));

    let copy = duplicate_rule(&rules, &[], "a", "copy-id".into()).expect("duplicate");
    assert_eq!(copy.id, "copy-id");
    assert_eq!(copy.pattern, rules[0].pattern);
    assert!(duplicate_rule(&rules, &[], "missing", "x".into()).is_none());
}

#[test]
fn new_rule_defaults_and_validation_per_mode() {
    let breakpoint = new_rule(RuleEditorMode::Breakpoints, None);
    assert_eq!(breakpoint.stages, ["request", "response"]);
    assert_eq!(breakpoint.breakpoint, Some(true));
    let script = new_rule(RuleEditorMode::Scripts, Some("f1".into()));
    assert_eq!(script.stages, ["request"]);
    assert_eq!(script.breakpoint, Some(false));
    assert_eq!(script.folder_id.as_deref(), Some("f1"));
    assert!(
        script
            .script
            .as_deref()
            .is_some_and(|s| s.contains("async function onRequest"))
    );
    assert!(validate_rule_draft(RuleEditorMode::Breakpoints, &breakpoint).is_ok());
    let mut empty = breakpoint.clone();
    empty.stages.clear();
    assert!(validate_rule_draft(RuleEditorMode::Breakpoints, &empty).is_err());
}

#[test]
fn rule_editor_keeps_the_draft_on_409_and_resolves_the_conflict_both_ways() {
    // Keep-local path: rebases the draft on the newer revision and overwrites on the next save.
    let bridge = mock_with_rules(vec![rule("a", None, Some(1.0))], vec![], 1);
    let mut model = RuleEditorModel::new(RuleEditorMode::Breakpoints, None);
    model.refresh(&bridge).expect("load");
    assert!(model.begin_edit("a"));
    model.update_draft(|r| r.pattern = "*local-edit*".into());
    assert!(model.is_dirty());

    let mut remote = rule("a", None, Some(1.0));
    remote.pattern = "*remote-edit*".into();
    bridge
        .save_rules(RuleKind::Breakpoints, vec![remote], 1)
        .expect("remote writer wins first");

    let outcome = model.save_draft(&bridge);
    assert!(
        matches!(outcome, SaveOutcome::Conflict(_)),
        "stale revision → 409 conflict, got {outcome:?}"
    );
    assert!(model.conflict.is_some());
    let draft = model.editing.clone().expect("draft kept after 409");
    assert_eq!(draft.rule.pattern, "*local-edit*");
    assert_eq!(draft.base_revision, Some(1));

    model
        .keep_local_after_conflict(&bridge)
        .expect("keep local");
    assert!(model.conflict.is_none());
    assert_eq!(
        model.editing.as_ref().and_then(|d| d.base_revision),
        Some(2)
    );
    assert_eq!(
        model.save_draft(&bridge),
        SaveOutcome::Saved {
            close_window: false
        }
    );
    assert_eq!(
        bridge.snapshot().expect("snapshot").rules[0].pattern,
        "*local-edit*"
    );

    // Reload path: takes the newer stored rule and discards local edits.
    let bridge = mock_with_rules(vec![rule("a", None, Some(1.0))], vec![], 1);
    let mut model = RuleEditorModel::new(RuleEditorMode::Breakpoints, None);
    model.refresh(&bridge).expect("load");
    model.begin_edit("a");
    model.update_draft(|r| r.pattern = "*mine*".into());
    let mut theirs = rule("a", None, Some(1.0));
    theirs.pattern = "*theirs*".into();
    bridge
        .save_rules(RuleKind::Breakpoints, vec![theirs], 1)
        .expect("remote save");
    assert!(matches!(
        model.save_draft(&bridge),
        SaveOutcome::Conflict(_)
    ));
    model.reload_after_conflict(&bridge).expect("reload");
    assert_eq!(
        model.editing.as_ref().map(|d| d.rule.pattern.as_str()),
        Some("*theirs*")
    );
    assert!(!model.is_dirty());
    assert!(model.conflict.is_none());
}

#[test]
fn rule_editor_validates_before_calling_the_engine() {
    let bridge = mock_with_rules(vec![], vec![], 0);
    let mut model = RuleEditorModel::new(RuleEditorMode::Scripts, None);
    model.refresh(&bridge).expect("load");
    model.begin_new(None);
    model.update_draft(|r| r.stages.clear());
    assert!(matches!(model.save_draft(&bridge), SaveOutcome::Invalid(_)));
    assert!(model.editing.is_some(), "invalid drafts stay open");
    assert!(
        !bridge.calls().iter().any(|c| c == "save_rules"),
        "invalid drafts never reach the engine"
    );
}

// ===========================================================================
// 5. Tools Compare, Settings, ConnectDevice QR, CommandPalette
// ===========================================================================

fn compare_record(body: &str, status: u16) -> Value {
    json!({
        "id": "a", "url": "https://api.example.com/v1/items", "method": "GET", "state": "complete",
        "request": { "headers": [["Accept", "application/json"]], "body": "" },
        "response": { "statusCode": status, "headers": [["Content-Type", "application/json"], ["X-Request-Id", "r1"]], "body": body }
    })
}

#[test]
fn compare_honors_ignored_keys_pointers_and_dotted_paths() {
    let left = compare_record(r#"{"id":1,"data":{"ts":5,"v":1}}"#, 200);
    let right = compare_record(r#"{"id":2,"data":{"ts":6,"v":1}}"#, 200);
    let base = CompareOptions::default();
    assert_eq!(base.section, CompareSection::Response);
    assert_eq!(compare_captures(&left, &right, &base).total_changes, 2);
    for ignore in ["id", "/response/body/id"] {
        let options = CompareOptions {
            ignore_fields: vec![ignore.into(), "response.body.data.ts".into()],
            ..base.clone()
        };
        let result = compare_captures(&left, &right, &options);
        assert_eq!(
            result.total_changes, 0,
            "ignoring {ignore}: {:?}",
            result.changes
        );
    }
    let sections: Vec<_> = CompareSection::ALL.iter().map(|s| s.key()).collect();
    assert_eq!(sections, ["request", "response", "events"]);
}

#[test]
fn compare_events_are_keyed_by_sequence_or_id() {
    let make = |data: &str, id: &str, sequence: u64| json!({"state": "complete", "events": [{"sequence": sequence, "id": id, "data": data}]});
    let (a, b) = (make(r#"{"t":"x"}"#, "e1", 0), make(r#"{"t":"y"}"#, "e1", 7));
    let options = CompareOptions {
        section: CompareSection::Events,
        ..Default::default()
    };
    let by_sequence = compare_captures(&a, &b, &options);
    assert!(
        by_sequence
            .changes
            .iter()
            .any(|c| c.path.starts_with("/events/0/0"))
    );
    let by_id = compare_captures(
        &a,
        &b,
        &CompareOptions {
            event_key: EventKey::Id,
            ..options
        },
    );
    assert_eq!(by_id.total_changes, 1);
    assert_eq!(by_id.changes[0].path, "/events/e1/0/data/t");
}

#[test]
fn unified_patch_and_run_comparison_produce_parseable_diffs() {
    let patch = unified_patch("A.json", "B.json", "x\nsame\n", "y\nsame\n", 3);
    assert!(
        patch.contains("--- A.json") && patch.contains("+++ B.json"),
        "{patch}"
    );
    assert!(patch.contains("-x") && patch.contains("+y"));
    assert_eq!(
        unified_patch("A.json", "B.json", "same\n", "same\n", 3),
        "",
        "identical inputs produce no patch"
    );

    let options = CompareOptions::default();
    let outcome = run_comparison(
        &compare_record(r#"{"a":1}"#, 200),
        &compare_record(r#"{"a":2}"#, 200),
        &options,
        ("A", "B"),
    );
    assert_eq!(outcome.comparison.total_changes, 1);
    assert!(outcome.patch.contains("--- A.json"));
    assert_eq!(diff_files(&outcome.patch).expect("patch parses").len(), 1);
    let same = run_comparison(
        &compare_record(r#"{"a":1}"#, 200),
        &compare_record(r#"{"a":1}"#, 200),
        &options,
        ("A", "B"),
    );
    assert!(same.patch.is_empty());
    assert!(diff_files("   ").expect("blank").is_empty());

    let ignored = CompareOptions {
        ignore_fields: vec!["a".into()],
        ..options
    };
    let outcome = run_comparison(
        &compare_record(r#"{"a":1}"#, 200),
        &compare_record(r#"{"a":2}"#, 200),
        &ignored,
        ("A", "B"),
    );
    assert_eq!(outcome.comparison.total_changes, 0);
}

#[test]
fn tools_window_lists_every_tool_and_filters_by_alias() {
    let listed: Vec<ToolId> = TOOL_GROUPS
        .iter()
        .flat_map(|(_, tools)| tools.iter().copied())
        .collect();
    for tool in ToolId::ALL {
        assert!(
            listed.contains(&tool),
            "{tool:?} is missing from the Tools window groups"
        );
    }
    assert_eq!(TOOL_GROUPS.len(), 4);
    let groups = matching_groups("compare");
    assert!(
        groups
            .iter()
            .any(|(_, tools)| tools.contains(&ToolId::Compare))
    );
    assert!(matching_groups("zzzz-no-such-tool").is_empty());
}

#[test]
fn settings_draft_hydrates_once_and_tracks_dirty_state() {
    let settings = Settings::default();
    let mut hydration = DraftHydration::default();
    assert!(
        hydration.offer(false, &settings).is_none(),
        "nothing loads before the first connected state"
    );
    assert!(!hydration.is_hydrated());
    let mut draft = hydration
        .offer(true, &settings)
        .expect("first connected snapshot hydrates");
    assert!(hydration.is_hydrated());
    let mut other = settings.clone();
    other.proxy_port = 9999;
    assert!(
        hydration.offer(true, &other).is_none(),
        "later snapshots never overwrite the user's draft"
    );

    assert!(!draft.is_dirty(&settings));
    draft.proxy_port = "8081".into();
    assert!(draft.is_dirty(&settings));
    draft.proxy_port = settings.proxy_port.to_string();
    assert!(!draft.is_dirty(&settings));
    draft.lan_enabled = true;
    assert_eq!(draft.listen_host(), "0.0.0.0");
    assert!(draft.is_dirty(&settings));
    draft.lan_enabled = false;

    draft.tls_domains = vec![
        " API.Example.test ".into(),
        "api.example.test".into(),
        String::new(),
    ];
    assert_eq!(
        draft.normalized_domains(),
        ["api.example.test"],
        "trim, lower-case and dedupe"
    );
    assert!(draft.is_dirty(&settings));
    let update = draft.to_update().expect("valid draft");
    assert_eq!(update.proxy_port, Some(settings.proxy_port));
    assert_eq!(
        update.tls_domains.as_deref(),
        Some(&["api.example.test".to_string()][..])
    );

    for bad in ["80", "70000", "12a", "", " "] {
        draft.proxy_port = bad.into();
        assert_eq!(draft.port_error(), Some(PORT_ERROR), "port {bad:?}");
        assert!(draft.to_update().is_err());
    }
    assert_eq!(
        SettingsDraft::from_settings(&settings).tls_domains,
        vec![String::new()],
        "empty list shows one blank row"
    );
}

#[test]
fn connect_device_qr_matrix_is_a_valid_deterministic_symbol() {
    let payload = "WIFI:T:ADB;S:studio-ABC123;P:123456;;";
    let matrix = qr_matrix(payload).expect("QR for pairing payload");
    assert!(
        matrix.width >= 21 && (matrix.width - 21) % 4 == 0,
        "QR sizes are 21 + 4k, got {}",
        matrix.width
    );
    assert_eq!(matrix.modules.len(), matrix.width * matrix.width);
    // Top-left finder pattern: a dark 7×7 ring with a one-module separator.
    for i in 0..7 {
        assert!(
            matrix.is_dark(i, 0) && matrix.is_dark(0, i),
            "finder ring at {i}"
        );
    }
    assert!(!matrix.is_dark(7, 0) && !matrix.is_dark(0, 7));
    assert!(
        !matrix.is_dark(matrix.width, 0),
        "out of range reads as light"
    );
    assert_eq!(
        qr_matrix(payload),
        Some(matrix),
        "same payload → same symbol"
    );
    assert!(
        qr_matrix(&"a".repeat(5_000)).is_none(),
        "payloads beyond version 40 are refused"
    );
}

#[test]
fn command_palette_fuzzy_search_ranks_and_keeps_six_recents() {
    assert_eq!(RECENT_LIMIT, 6);
    let mut recent: Vec<String> = Vec::new();
    for n in 0..9 {
        recent = push_recent(&recent, &format!("cmd-{n}"), RECENT_LIMIT);
    }
    assert_eq!(recent.len(), 6, "max 6 recents");
    assert_eq!(recent[0], "cmd-8");
    assert_eq!(recent[5], "cmd-3");
    recent = push_recent(&recent, "cmd-4", RECENT_LIMIT);
    assert_eq!(
        recent.iter().filter(|r| *r == "cmd-4").count(),
        1,
        "re-running moves to the front"
    );
    assert_eq!(recent[0], "cmd-4");

    assert_eq!(fuzzy_score("", "Anything").map(|h| h.score), Some(0.0));
    assert!(fuzzy_score("zzz", "Settings").is_none());
    let prefix = fuzzy_score("set", "Settings").expect("prefix");
    let subsequence = fuzzy_score("stg", "Settings").expect("subsequence");
    assert!(
        prefix.score > subsequence.score,
        "contiguous word-start beats scattered letters"
    );
    assert_eq!(prefix.indexes, [0, 1, 2]);
    let mid = fuzzy_score("ing", "Settings").expect("mid-word");
    assert!(prefix.score > mid.score, "word boundary bonus");
}

#[test]
fn command_palette_commands_are_unique_and_exact_titles_rank_first() {
    let commands = build_commands(&PaletteContext {
        proxy_running: true,
        ..PaletteContext::default()
    });
    assert!(
        commands.len() >= 20,
        "palette lists tools, setup, layout and theme commands"
    );
    let unique: HashSet<_> = commands.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        unique.len(),
        commands.len(),
        "command ids are unique (they persist as recents)"
    );
    let tool_ids: HashSet<_> = ToolId::ALL.iter().map(|t| tool_command_id(*t)).collect();
    assert_eq!(tool_ids.len(), ToolId::ALL.len());
    for id in &tool_ids {
        assert!(unique.contains(id), "tool command {id} is registered");
    }

    for pick in [0, 3, commands.len() / 2, commands.len() - 1] {
        let hits = filter_commands(&commands, &commands[pick].title, &[]);
        let top = hits.first().expect("exact title matches");
        assert_eq!(
            commands[top.0].title, commands[pick].title,
            "exact title ranks first"
        );
    }
    // No query: recents first (newest first), then the reference order.
    let recent = vec![commands[5].id.clone(), commands[2].id.clone()];
    let order: Vec<usize> = filter_commands(&commands, "", &recent)
        .into_iter()
        .map(|(i, _)| i)
        .collect();
    assert_eq!(&order[..4], &[5, 2, 0, 1]);
    assert_eq!(order.len(), commands.len());
}

// ===========================================================================
// 6. Theme, preferences, menus, windows
// ===========================================================================

#[test]
fn palette_selection_and_traffic_selection_differ_per_m10() {
    let dark = StreamglassPalette::dark();
    assert_eq!(dark.mode, ThemeMode::Dark);
    assert_eq!(dark.selection.to_hex_string(), "#2b3765");
    assert_eq!(dark.traffic_selection.to_hex_string(), "#2c3c72");
    assert_ne!(
        dark.selection, dark.traffic_selection,
        "traffic rows use --traffic-selection, nav rows --selection"
    );

    let light = StreamglassPalette::light();
    assert_eq!(light.mode, ThemeMode::Light);
    assert_eq!(light.selection.to_hex_string(), "#d5ddfa");
    assert_eq!(light.traffic_selection.to_hex_string(), "#d0dafa");
    assert_ne!(light.selection, light.traffic_selection);

    assert_eq!(StreamglassPalette::for_mode(ThemeMode::Dark), dark);
    assert_eq!(StreamglassPalette::for_mode(ThemeMode::Light), light);
    assert_ne!(dark.bg, light.bg);
    assert_ne!(dark.text, light.text);
    assert_eq!(
        (ThemeMode::Dark.toggled(), ThemeMode::Light.toggled()),
        (ThemeMode::Light, ThemeMode::Dark)
    );
    assert_eq!(ThemeMode::parse("light"), ThemeMode::Light);
    assert_eq!(
        ThemeMode::parse("anything else"),
        ThemeMode::Dark,
        "dark is the default"
    );
}

#[test]
fn window_specs_match_the_electron_window_table() {
    let main = WindowKind::Main.spec();
    assert_eq!(
        (main.width, main.height, main.min_size),
        (1480.0, 940.0, Some((900.0, 600.0)))
    );
    assert_eq!(main.traffic_light, metrics::TRAFFIC_LIGHT_MAIN);
    let cases = [
        (WindowKind::Breakpoints, 1100.0, 760.0),
        (WindowKind::Scripts, 1100.0, 820.0),
        (WindowKind::Paused, 1400.0, 900.0),
        (WindowKind::Settings, 860.0, 700.0),
        (WindowKind::ConnectDevice, 860.0, 760.0),
        (WindowKind::Tools, 1100.0, 850.0),
        (WindowKind::DetachedInspector, 1100.0, 940.0),
    ];
    for (kind, width, height) in cases {
        let spec = kind.spec();
        assert_eq!((spec.width, spec.height), (width, height), "{kind:?}");
        assert_eq!(spec.traffic_light, metrics::TRAFFIC_LIGHT_AUX);
    }
    let about = WindowKind::About.spec();
    assert_eq!(
        (
            about.width,
            about.height,
            about.resizable,
            about.minimizable
        ),
        (380.0, 560.0, false, false)
    );
    assert_eq!(MAX_OPEN_WINDOWS, 8);
    assert_eq!(EVENT_PUMP_INTERVAL.as_millis(), 16);
}

#[test]
fn eighteen_preference_keys_round_trip_with_renderer_defaults() {
    assert_eq!(LOCAL_STORAGE_KEYS.len(), 18);
    let unique: HashSet<_> = LOCAL_STORAGE_KEYS.iter().collect();
    assert_eq!(unique.len(), 18, "keys are unique");
    for key in [
        "theme",
        "streamglass.sidebar.pinned",
        "streamglass.columns.v1",
        "streamglass.columnWidths.v1",
        "streamglass.update.dismissed",
    ] {
        assert!(LOCAL_STORAGE_KEYS.contains(&key), "{key}");
    }

    let defaults = UiPreferences::default();
    assert_eq!(defaults.theme, ThemeMode::Dark);
    assert!(defaults.sidebar_pinned);
    assert_eq!(defaults.sidebar_width, 216.0);
    assert_eq!(defaults.inspector_position, InspectorPosition::Below);
    assert_eq!(
        (defaults.inspector_width, defaults.inspector_height),
        (440.0, 320.0)
    );
    assert!(!defaults.inspector_hidden && !defaults.onboarding_done);
    assert!(!defaults.ssl_column_shown && !defaults.fields_column_shown);
    assert!(
        defaults.hidden_domains.is_empty()
            && defaults.palette_recent.is_empty()
            && defaults.device_labels.is_empty()
    );
    assert_eq!(defaults.update_dismissed, None);
    assert_eq!(defaults.ui_zoom, 0.0);

    let value = defaults.to_json_value();
    let object = value
        .as_object()
        .expect("preferences serialize as an object");
    for key in LOCAL_STORAGE_KEYS {
        assert!(
            object.contains_key(key),
            "serialized preferences carry {key}"
        );
    }
    assert!(
        object.contains_key(prefs::KEY_UI_ZOOM),
        "uiZoom replaces Electron's ui-zoom.json"
    );
    assert!(object.contains_key(prefs::KEY_ID_COLUMN));
    assert!(object.contains_key(prefs::KEY_GLASS_CHROME));
    assert!(defaults.glass_chrome);
    assert_eq!(
        object.len(),
        21,
        "18 localStorage keys + uiZoom + idColumn + glassChrome"
    );
    assert_eq!(UiPreferences::from_json_value(&value), defaults);
}

#[test]
fn preferences_persist_to_disk_and_sanitize_hostile_input() {
    let dir = scratch_dir("prefs");
    let mut prefs = UiPreferences::default();
    prefs.theme = ThemeMode::Light;
    prefs.sidebar_pinned = false;
    prefs.columns = vec![ColumnId::Request, ColumnId::Status];
    prefs.column_widths.insert(ColumnId::Request, 400);
    prefs.palette_recent = ids(&["x", "y"]);
    prefs.update_dismissed = Some("1.1.4".into());
    save_preferences(&dir, &prefs).expect("save");
    assert_eq!(load_preferences(&dir), prefs);
    assert!(dir.join(prefs::PREFERENCES_FILE).is_file());

    let mut store = PreferencesStore::load(&dir);
    store
        .update(|p| p.inspector_hidden = true)
        .expect("update persists");
    assert!(PreferencesStore::load(&dir).get().inspector_hidden);

    // Hostile on-disk content falls back to defaults / clamps instead of crashing.
    std::fs::write(dir.join(prefs::PREFERENCES_FILE), "{ not json").expect("write corrupt file");
    assert_eq!(load_preferences(&dir), UiPreferences::default());
    let hostile = json!({
        "streamglass.sidebar.width": 99_999,
        "streamglass.inspector.width": "oops",
        "streamglass.columns.v1": ["method", "bogus", "method"],
        "uiZoom": 50,
    });
    let loaded = UiPreferences::from_json_value(&hostile);
    assert!(
        (180.0..=420.0).contains(&loaded.sidebar_width),
        "sidebar width clamps to 180..=420"
    );
    assert_eq!(
        loaded.inspector_width, 440.0,
        "unparseable values use the renderer default"
    );
    assert_eq!(
        loaded
            .columns
            .iter()
            .filter(|c| **c == ColumnId::Method)
            .count(),
        1,
        "columns are deduped"
    );
    assert!(loaded.columns.iter().all(|c| ColumnId::ALL.contains(c)));
    assert!((-2.0..=2.0).contains(&loaded.ui_zoom));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preference_helpers_cap_recents_zoom_and_favorites() {
    let mut prefs = UiPreferences::default();
    for n in 0..9 {
        prefs.push_palette_recent(&format!("cmd-{n}"));
    }
    assert_eq!(prefs.palette_recent.len(), prefs::PALETTE_RECENT_LIMIT);
    assert_eq!(prefs.palette_recent[0], "cmd-8");

    assert_eq!(prefs.step_ui_zoom(ZoomChange::In), 0.5);
    for _ in 0..10 {
        prefs.step_ui_zoom(ZoomChange::In);
    }
    assert_eq!(prefs.ui_zoom, 2.0, "zoom clamps at +2");
    assert!(
        (prefs.ui_zoom_factor() - 1.44).abs() < 0.001,
        "factor = 1.2^level"
    );
    for _ in 0..20 {
        prefs.step_ui_zoom(ZoomChange::Out);
    }
    assert_eq!(prefs.ui_zoom, -2.0, "zoom clamps at -2");
    assert_eq!(prefs.step_ui_zoom(ZoomChange::Reset), 0.0);

    prefs.toggle_hidden_domain("tracker.example.test", true);
    assert_eq!(prefs.hidden_domains, ["tracker.example.test"]);
    prefs.toggle_hidden_domain("tracker.example.test", false);
    assert!(prefs.hidden_domains.is_empty());

    prefs
        .favorites
        .toggle(FavoriteKind::Devices, "dev-1", "Pixel");
    assert!(prefs.favorites.contains(FavoriteKind::Devices, "dev-1"));
    prefs
        .favorites
        .toggle(FavoriteKind::Devices, "dev-1", "Pixel");
    assert!(prefs.favorites.is_empty());
    assert_eq!(prefs::clamp_sidebar_width(10.0), 180.0);
    assert_eq!(prefs::clamp_sidebar_width(10_000.0), 420.0);
}

fn find_item<'a>(menus: &'a [Menu], action_name: &str) -> Option<&'a MenuItem> {
    fn walk<'a>(items: &'a [MenuItem], name: &str) -> Option<&'a MenuItem> {
        items.iter().find_map(|item| match item {
            MenuItem::Action { action, .. } if action.name() == name => Some(item),
            MenuItem::Submenu(menu) => walk(&menu.items, name),
            _ => None,
        })
    }
    menus.iter().find_map(|m| walk(&m.items, action_name))
}

#[test]
fn native_menu_bar_follows_menu_state_rules() {
    let menus = build_native_menus(&MenuState::default());
    let names: Vec<String> = menus.iter().map(|m| m.name.to_string()).collect();
    assert_eq!(
        names,
        [
            "Streamglass",
            "File",
            "Edit",
            "Capture",
            "Inspect",
            "Rules",
            "Tools",
            "Certificate / Setup",
            "View",
            "Window",
            "Help"
        ]
    );
    for stateful in [
        "streamglass::OpenSettings",
        "streamglass::ToggleCapture",
        "streamglass::ExportAll",
    ] {
        assert!(
            find_item(&menus, stateful).expect(stateful).is_disabled(),
            "{stateful} needs an active window"
        );
    }
    assert!(
        !find_item(&menus, "streamglass::OpenAbout")
            .expect("about")
            .is_disabled()
    );

    let ready = MenuState {
        role: MenuWindowRole::Main,
        ready: true,
        has_records: true,
        ..MenuState::default()
    };
    let menus = build_native_menus(&ready);
    assert!(
        !find_item(&menus, "streamglass::OpenSettings")
            .expect("settings")
            .is_disabled()
    );
    assert!(
        find_item(&menus, "streamglass::ExportCurl")
            .expect("curl")
            .is_disabled(),
        "needs a selection"
    );
    assert!(
        find_item(&menus, "streamglass::ThemeDark")
            .expect("dark")
            .is_checked()
    );

    let detached = MenuState {
        role: MenuWindowRole::Detached,
        selected: true,
        ..ready
    };
    let menus = build_native_menus(&detached);
    assert!(
        find_item(&menus, "streamglass::DetachInspector")
            .expect("detach")
            .is_disabled()
    );
    assert!(
        find_item(&menus, "streamglass::FocusSearch")
            .expect("search")
            .is_disabled()
    );
    let modal = MenuState {
        modal: true,
        ..ready
    };
    assert!(
        find_item(&build_native_menus(&modal), "streamglass::ThemeDark")
            .expect("dark")
            .is_disabled()
    );
}

#[test]
fn menu_state_is_derived_from_the_store_without_traffic_content() {
    let mut store = store_with_rows(&[("a", "GET", "https://x.test/a", 1.0)]);
    store.update_table_selection(SelectionInput::Only("a".into()));
    let state = MenuState::from_store(&store, MenuWindowRole::Main);
    assert!(state.is_inspectable() && state.has_records && state.has_response);
    assert!(state.proxy_running);
    assert_eq!(state.capture_label(), "Pause Capture and Rules");
    assert_eq!(state.proxy_label(), "Stop Proxy");
    store.overlay = ActiveOverlay::CommandPalette;
    assert!(
        !MenuState::from_store(&store, MenuWindowRole::Main).active(),
        "modals disable the menu"
    );
    std::sync::Arc::make_mut(&mut store.snapshot.settings)
        .settings
        .capture_paused = true;
    assert_eq!(
        MenuState::from_store(&store, MenuWindowRole::Main).capture_label(),
        "Resume Capture and Rules"
    );
}

fn route_cases() -> Vec<(UtilityWindowRoute, WindowKey)> {
    vec![
        (
            UtilityWindowRoute::Breakpoints { record_id: None },
            WindowKey::Breakpoints { record_id: None },
        ),
        (
            UtilityWindowRoute::Scripts {
                record_id: Some("r".into()),
            },
            WindowKey::Scripts {
                record_id: Some("r".into()),
            },
        ),
        (
            UtilityWindowRoute::Paused {
                token: None,
                automatic: false,
            },
            WindowKey::Paused,
        ),
        (
            UtilityWindowRoute::Tools {
                tool: None,
                record_id: None,
            },
            WindowKey::Tools,
        ),
        (
            UtilityWindowRoute::Settings {
                section: Some(SettingsSection::Agent),
            },
            WindowKey::Settings,
        ),
        (
            UtilityWindowRoute::ConnectDevice {
                page: Some(SetupPage::Mac),
            },
            WindowKey::ConnectDevice,
        ),
        (UtilityWindowRoute::About, WindowKey::About),
        (
            UtilityWindowRoute::DetachedInspector {
                record_id: "r".into(),
            },
            WindowKey::DetachedInspector {
                record_id: "r".into(),
            },
        ),
    ]
}

#[test]
fn window_registry_enforces_singletons_and_the_eight_window_cap() {
    let mut registry: WindowRegistry<u32> = WindowRegistry::default();
    for (route, key) in route_cases() {
        assert_eq!(WindowKey::from_route(&route), key);
    }
    assert_eq!(WindowKey::Main.kind(), WindowKind::Main);

    // Singletons route into the existing window and focus it.
    registry.register(WindowKey::Main, 1);
    registry.register(WindowKey::Settings, 2);
    let settings = UtilityWindowRoute::Settings { section: None };
    assert_eq!(
        registry.decide(&settings),
        WindowOpenDecision::Existing {
            handle: 2,
            focus: true
        }
    );
    registry.register(WindowKey::Settings, 20);
    assert_eq!(
        registry.count(),
        2,
        "re-registering a singleton replaces it"
    );
    assert_eq!(registry.handle(&WindowKey::Settings), Some(20));

    // Rule windows are keyed by their seed record; others open fresh.
    assert_eq!(
        registry.decide(&UtilityWindowRoute::Breakpoints {
            record_id: Some("x".into())
        }),
        WindowOpenDecision::OpenNew { focus: true }
    );

    // Fill up to the cap.
    for (n, key) in [
        WindowKey::Tools,
        WindowKey::ConnectDevice,
        WindowKey::About,
        WindowKey::Breakpoints { record_id: None },
        WindowKey::DetachedInspector {
            record_id: "a".into(),
        },
        WindowKey::Scripts { record_id: None },
    ]
    .into_iter()
    .enumerate()
    {
        registry.register(key, 100 + n as u32);
    }
    assert_eq!(registry.count(), MAX_OPEN_WINDOWS);
    assert_eq!(
        registry.decide(&UtilityWindowRoute::DetachedInspector {
            record_id: "b".into()
        }),
        WindowOpenDecision::LimitReached,
        "9th window refused"
    );
    assert_eq!(
        registry.decide(&UtilityWindowRoute::DetachedInspector {
            record_id: "a".into()
        }),
        WindowOpenDecision::Existing {
            handle: 104,
            focus: true
        },
        "existing windows still route at the cap"
    );
    assert_eq!(
        streamglass_ui::windows::WINDOW_LIMIT_MESSAGE,
        "Close a window before opening another"
    );
    assert!(registry.is_open(WindowKind::Tools));

    // Automatic breakpoint arrivals take focus but are silently dropped at the cap.
    let automatic = UtilityWindowRoute::Paused {
        token: Some("t".into()),
        automatic: true,
    };
    assert_eq!(registry.decide(&automatic), WindowOpenDecision::Ignore);
    assert_eq!(
        registry.decide(&UtilityWindowRoute::Paused {
            token: None,
            automatic: false
        }),
        WindowOpenDecision::LimitReached
    );
    assert_eq!(registry.unregister(102), Some(WindowKey::About));
    assert_eq!(
        registry.decide(&automatic),
        WindowOpenDecision::OpenNew { focus: true },
        "breakpoint arrivals focus the window"
    );
    registry.register(WindowKey::Paused, 7);
    assert_eq!(
        registry.decide(&automatic),
        WindowOpenDecision::Existing {
            handle: 7,
            focus: true
        }
    );
    assert_eq!(
        registry.decide(&UtilityWindowRoute::Paused {
            token: None,
            automatic: false
        }),
        WindowOpenDecision::Existing {
            handle: 7,
            focus: true
        },
        "manual opens focus"
    );
}

#[test]
fn lan_prompt_is_suppressed_by_settings_setup_tour_and_device_editor() {
    let mut windows: WindowRegistry<u32> = WindowRegistry::default();
    let none = ActiveOverlay::None;
    windows.register(WindowKey::Tools, 1);
    assert!(!security_prompts::lan_suppressed(&windows, &none));
    windows.register(WindowKey::Settings, 2);
    assert!(security_prompts::lan_suppressed(&windows, &none));
    windows.unregister(2);
    windows.register(WindowKey::ConnectDevice, 3);
    assert!(security_prompts::lan_suppressed(&windows, &none));
    windows.unregister(3);
    assert!(!security_prompts::lan_suppressed(&windows, &none));
    for overlay in [
        ActiveOverlay::Onboarding,
        ActiveOverlay::Walkthrough,
        ActiveOverlay::CustomizeDevice {
            device_id: "d".into(),
        },
    ] {
        assert!(
            security_prompts::lan_suppressed(&windows, &overlay),
            "{overlay:?}"
        );
    }
    assert!(!security_prompts::lan_suppressed(
        &windows,
        &ActiveOverlay::CommandPalette
    ));

    // `AppStore::lan_prompt_suppressed` delegates to the same rule.
    let mut store = AppStore::default();
    assert!(!store.lan_prompt_suppressed());
    for (overlay, suppressed) in [
        (ActiveOverlay::Onboarding, true),
        (ActiveOverlay::Walkthrough, true),
        (
            ActiveOverlay::CustomizeDevice {
                device_id: "d".into(),
            },
            true,
        ),
        (ActiveOverlay::CommandPalette, false),
        (ActiveOverlay::None, false),
    ] {
        store.overlay = overlay.clone();
        assert_eq!(store.lan_prompt_suppressed(), suppressed, "{overlay:?}");
    }
}

#[test]
fn overlay_and_tour_constants_match_the_reference() {
    assert_eq!(onboarding::STEP_COUNT, 5);
    assert_eq!(walkthrough::STOPS.len(), 9);
    assert_eq!(
        onboarding::step_to(0, -1, 5),
        0,
        "tour step clamps at the start"
    );
    assert_eq!(onboarding::step_to(4, 1, 5), 4, "…and at the end");
    assert_eq!(onboarding::step_to(1, 2, 5), 3);
    assert!(ActiveOverlay::CommandPalette.is_modal());
    assert!(!ActiveOverlay::None.is_modal());
}

#[test]
fn shortcuts_and_key_bindings_are_complete_and_parse() {
    assert_eq!(ShortcutGroup::ALL.len(), 7);
    assert!(!actions::SHORTCUTS.is_empty());
    // Building the bindings panics on an invalid keystroke, so this also validates every key string.
    assert!(!actions::key_bindings().is_empty());
    let grouped = streamglass_ui::overlays::shortcut_sheet::grouped();
    let listed: usize = grouped.iter().map(|(_, specs)| specs.len()).sum();
    assert_eq!(
        listed,
        actions::SHORTCUTS.len(),
        "the cheat sheet lists every shortcut"
    );
}

// ===========================================================================
// 7. Bridge, MockBridge and keyed-codec hooks
// ===========================================================================

#[test]
fn bridge_exposes_exactly_76_operations_including_keyed_codec_hooks() {
    assert_eq!(BRIDGE_OPERATIONS.len(), 76);
    let unique: HashSet<_> = BRIDGE_OPERATIONS.iter().collect();
    assert_eq!(unique.len(), 76);
    for op in [
        "set_codec_key",
        "decode_record",
        "decode_pending_gate",
        "get_codecs",
        "save_codecs",
        "resolve_gate",
        "approve_lan",
        "rules_import",
        "devices_reboot_simulator",
        "set_record_saved",
        "export_bundle",
    ] {
        assert!(BRIDGE_OPERATIONS.contains(&op), "{op}");
    }
}

#[test]
fn codec_decode_payloads_parse_from_engine_json() {
    let decoded = parse_codec_decode(
        json!({"codecId": "aes-1", "body": "{\"ok\":true}", "editable": true, "warning": ""}),
    )
    .expect("full payload");
    assert_eq!(
        (
            decoded.codec_id.as_str(),
            decoded.body.as_str(),
            decoded.editable
        ),
        ("aes-1", "{\"ok\":true}", true)
    );
    let minimal = parse_codec_decode(json!({"body": "plain"})).expect("body only");
    assert_eq!(
        (
            minimal.codec_id.as_str(),
            minimal.editable,
            minimal.warning.as_str()
        ),
        ("", false, "")
    );
    assert!(
        parse_codec_decode(json!({"codecId": "x"})).is_err(),
        "payloads without a body are rejected"
    );
}

#[test]
fn mock_bridge_streams_coalesced_events_and_records_calls() {
    let bridge = MockBridge::new(scratch_dir("mock-events"));
    let (sink, receiver) = ui_event_channel();
    bridge.subscribe(sink);
    assert!(bridge.calls().contains(&"subscribe".to_string()));

    let mut first = EngineSnapshot::default();
    first.revision = 1;
    let mut second = EngineSnapshot::default();
    second.revision = 2;
    bridge.set_snapshot(first);
    bridge.set_snapshot(second);
    bridge.emit(UiEvent::ConnectionLost("offline".into()));
    let events = receiver.drain();
    assert_eq!(
        events.len(),
        2,
        "consecutive StateUpdated events coalesce to the newest"
    );
    match &events[0] {
        UiEvent::StateUpdated(snapshot) => assert_eq!(snapshot.revision, 2),
        other => panic!("expected StateUpdated, got {other:?}"),
    }
    assert_eq!(events[1], UiEvent::ConnectionLost("offline".into()));

    let mut store = AppStore::default();
    for event in events {
        store.apply_event(event);
    }
    assert!(!store.connected);
    assert_eq!(store.connection_error.as_deref(), Some("offline"));
    store.apply_event(UiEvent::ConnectionRestored);
    assert!(store.connected && store.connection_error.is_none());

    bridge.fail_next(BridgeError::NotFound("gone".into()));
    assert!(bridge.snapshot().is_err(), "fail_next injects one error");
    assert!(bridge.snapshot().is_ok(), "…and only one");
}

#[test]
fn mock_bridge_detail_round_trips_through_the_store_for_the_selected_row() {
    let bridge = MockBridge::new(scratch_dir("mock-detail"));
    let record = CaptureRecord {
        id: "rec-1".into(),
        url: "https://api.example.test/v1/items".into(),
        method: "GET".into(),
        kind: "http".into(),
        ..Default::default()
    };
    bridge.insert_detail(record.clone());
    let mut store = store_with_rows(&[("rec-1", "GET", "https://api.example.test/v1/items", 1.0)]);
    store.update_table_selection(SelectionInput::Only("rec-1".into()));
    store.set_record_detail(bridge.get_record_detail("rec-1".into()).expect("detail"));
    assert_eq!(
        store.selected_capture_detail().map(|d| d.id.as_str()),
        Some("rec-1")
    );
    // Detail for a record that is no longer focused is dropped.
    store.set_record_detail(Some(CaptureRecord {
        id: "other".into(),
        ..record
    }));
    assert!(store.selected_capture_detail().is_none());
}

// ===========================================================================
// 8. Window drag, close deferral and hover-expand oscillation regressions
// ===========================================================================

#[test]
fn every_window_kind_enables_app_owned_titlebar_drag() {
    use gpui_kit::MouseButton;
    use streamglass_ui::components::window_header::{DragDecision, WindowDragState};

    // Every WindowKind must map to a valid WindowSpec, and `window_options` must opt all
    // windows into app-owned titlebar dragging (`app_owns_titlebar_drag: true`) so full-header
    // drags and interactive opt-outs behave uniformly across the app.
    let kinds = [
        WindowKind::Main,
        WindowKind::DetachedInspector,
        WindowKind::Breakpoints,
        WindowKind::Scripts,
        WindowKind::Paused,
        WindowKind::Settings,
        WindowKind::ConnectDevice,
        WindowKind::Tools,
        WindowKind::About,
    ];
    for kind in kinds {
        let spec = kind.spec();
        assert!(
            spec.width > 0.0 && spec.height > 0.0,
            "{kind:?} spec must have non-zero size"
        );
    }

    let app_src = include_str!("../src/app.rs");
    let (_, options_source) = app_src
        .split_once("pub fn window_options(")
        .expect("window_options fn");
    let (fn_body, _) = options_source
        .split_once("\n}\n")
        .expect("end of window_options fn");
    assert!(
        fn_body.contains("app_owns_titlebar_drag: true"),
        "window_options must set app_owns_titlebar_drag: true for every WindowKind"
    );

    // Pure drag-arming state machine check.
    let mut drag = WindowDragState::default();
    drag.arm(false);
    assert!(drag.is_armed());
    assert_eq!(
        drag.decide_move(Some(MouseButton::Left)),
        DragDecision::StartMove
    );
    assert!(!drag.is_armed(), "decide_move disarms after starting move");

    let mut prevented = WindowDragState::default();
    prevented.arm(true);
    assert!(!prevented.is_armed());
    assert_eq!(
        prevented.decide_move(Some(MouseButton::Left)),
        DragDecision::Idle
    );
}

#[test]
fn all_windows_use_shared_drag_root_and_draggable_headers() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let windows = [
        ("workbench/root.rs", &["window_drag_root"][..]),
        ("workbench/toolbar.rs", &["window_header_frame"][..]),
        (
            "inspector/panel.rs",
            &["window_drag_root", "window_header_frame"][..],
        ),
        (
            "editors/rule_editor.rs",
            &["window_drag_root", "window_header_inline"][..],
        ),
        (
            "editors/paused_window.rs",
            &["window_drag_root", "window_header"][..],
        ),
        (
            "windows/settings_window.rs",
            &["window_drag_root", "aux_window_header"][..],
        ),
        (
            "windows/connect_device.rs",
            &["window_drag_root", "aux_window_header"][..],
        ),
        (
            "windows/about_window.rs",
            &["window_drag_root", "window_header_frame"][..],
        ),
        (
            "windows/tools_window.rs",
            &["window_drag_root", "aux_window_header"][..],
        ),
    ];
    for (rel, markers) in windows {
        let content = std::fs::read_to_string(manifest.join(rel)).expect(rel);
        for marker in markers {
            assert!(
                content.contains(marker),
                "{rel} must use shared header/drag helper `{marker}`"
            );
        }
    }
}

#[test]
fn overlay_host_root_does_not_track_focus_over_main_toolbar() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let host_source = include_str!("../src/overlays/host.rs");
    let render_start = host_source
        .find("impl Render for OverlayHost")
        .expect("OverlayHost Render impl");
    assert!(
        !host_source[render_start..].contains(".track_focus("),
        "OverlayHost::render's always-present inset_0 root must not call .track_focus(), because GPUI focus-on-mousedown calls window.prevent_default() ahead of Toolbar's window_drag_bar"
    );
    for layer in [
        "overlays/walkthrough.rs",
        "overlays/confirm_dialog.rs",
        "overlays/onboarding.rs",
        "overlays/shortcut_sheet.rs",
        "overlays/security_prompts.rs",
    ] {
        let src = std::fs::read_to_string(manifest.join(layer)).expect(layer);
        assert!(
            src.contains(".track_focus(&self.focus)"),
            "{layer} must track &self.focus on its active modal/prompt layer"
        );
    }
}

#[test]
fn close_buttons_never_call_reentrant_handle_update_remove_window() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let dialog_rs = std::fs::read_to_string(manifest.join("components/dialog.rs"))
        .expect("components/dialog.rs");
    assert!(
        dialog_rs.contains("cx.defer("),
        "components::dialog::close_window must defer handle.update removal to avoid re-entrant Window borrow drops"
    );
    let ui_rs = std::fs::read_to_string(manifest.join("windows/ui.rs")).expect("windows/ui.rs");
    assert!(
        ui_rs.contains("components::dialog") && !ui_rs.contains("handle.update("),
        "windows/ui.rs must delegate close_window to components::dialog rather than calling synchronous handle.update"
    );

    for dir in ["workbench", "inspector", "editors", "windows", "overlays"] {
        for (path, source) in read_sources(dir) {
            assert!(
                !source.contains(".update(cx, |_, window, _| window.remove_window())"),
                "{path} must not call synchronous handle.update(cx, ... window.remove_window()) inside click/action callbacks"
            );
        }
    }
}

#[test]
fn hover_expand_scripts_to_breakpoints_does_not_oscillate() {
    use gpui_kit::{point, px};
    use std::time::{Duration, Instant};
    use streamglass_ui::components::hover_button::{
        COLLAPSE_CLEANUP_MS, EXPAND_OUT_MS, HoverExpandTracker, HoverUpdate,
    };

    let t0 = Instant::now();
    let mut tracker = HoverExpandTracker::default();
    assert_eq!(
        tracker.set_hovered_at("scripts", true, Some(point(px(1270.0), px(25.0))), t0),
        HoverUpdate::Changed
    );
    assert!(tracker.is_hovered("scripts"));

    // Cursor moves left onto "breakpoints".
    let t1 = t0 + Duration::from_millis(80);
    assert_eq!(
        tracker.set_hovered_at("breakpoints", true, Some(point(px(1205.0), px(25.0))), t1),
        HoverUpdate::Changed
    );
    assert!(tracker.is_hovered("breakpoints"));
    assert!(!tracker.is_hovered("scripts"));
    assert!(tracker.is_collapsing("scripts"));

    // Stationary cursor sees "scripts" reflow back under (1205, 25): must stay IgnoredReflow.
    let t2 = t1 + Duration::from_millis(40);
    assert_eq!(
        tracker.set_hovered_at("scripts", true, Some(point(px(1206.0), px(25.0))), t2),
        HoverUpdate::IgnoredReflow
    );
    assert!(
        tracker.is_hovered("breakpoints"),
        "breakpoints must remain expanded"
    );
    assert!(
        !tracker.is_hovered("scripts"),
        "scripts must not steal hover back on reflow"
    );

    // Collapse finishes within EXPAND_OUT_MS and cleanup prunes collapsing entries at COLLAPSE_CLEANUP_MS.
    assert!(!tracker.prune(t1 + Duration::from_millis(EXPAND_OUT_MS - 1)));
    assert!(tracker.prune(t1 + Duration::from_millis(COLLAPSE_CLEANUP_MS)));
    assert_eq!(tracker.collapsing_count(), 0);
}

#[test]
fn settings_export_section_and_draft_metadata_roundtrip() {
    assert_eq!(SettingsSection::ALL.len(), 6);
    assert!(SettingsSection::ALL.contains(&SettingsSection::Export));
    assert_eq!(SettingsSection::Export.label(), "Export");

    let base = Settings {
        proxy_port: 9090,
        listen_host: "127.0.0.1".into(),
        ..Settings::default()
    };
    let mut draft = SettingsDraft::from_settings(&base);
    assert!(!draft.export_include_metadata);
    assert!(!draft.is_dirty(&base));
    draft.export_include_metadata = true;
    assert!(draft.is_dirty(&base));
    let update = draft.to_update().unwrap();
    assert_eq!(update.export_include_metadata, Some(true));
}

#[test]
fn store_report_rule_import_tracks_notices_and_routes_non_origin_windows() {
    let mut store = AppStore::default();
    let summary = RuleImportSummary {
        breakpoints: 2,
        scripts: 1,
    };
    let routes = store.report_rule_import(&summary, Some(RuleKind::Breakpoints));
    assert_eq!(
        routes,
        vec![UtilityWindowRoute::Scripts { record_id: None }]
    );
    assert_eq!(
        store.take_routes(),
        vec![UtilityWindowRoute::Scripts { record_id: None }]
    );

    let bp_notice = store
        .rule_import_notice(RuleKind::Breakpoints)
        .expect("breakpoint notice");
    let sc_notice = store
        .rule_import_notice(RuleKind::Scripts)
        .expect("script notice");
    assert_eq!(bp_notice.count, 2);
    assert_eq!(sc_notice.count, 1);

    store.dismiss_rule_import_notice(RuleKind::Breakpoints, bp_notice.id + 999);
    assert!(store.rule_import_notice(RuleKind::Breakpoints).is_some());
    store.dismiss_rule_import_notice(RuleKind::Breakpoints, bp_notice.id);
    assert!(store.rule_import_notice(RuleKind::Breakpoints).is_none());
}

#[test]
fn mock_bridge_export_include_metadata_and_rules_import() {
    let bridge = MockBridge::new(scratch_dir("export-and-import"));
    let mut record = CaptureRecord {
        id: "rec-export".into(),
        kind: "request".into(),
        method: "POST".into(),
        url: "https://api.example.test/v1/items".into(),
        state: "complete".into(),
        request: Some(HttpMessage {
            method: Some("POST".into()),
            url: Some("https://api.example.test/v1/items".into()),
            headers: vec![("content-type".into(), "application/json".into())],
            body: r#"{"ok":true}"#.into(),
            ..Default::default()
        }),
        response: Some(HttpMessage {
            status_code: Some(200),
            headers: vec![("content-type".into(), "text/plain".into())],
            body: "plain body".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    record.events = vec![SseEvent {
        sequence: 1,
        event: Some("delta".into()),
        data: Some(r#"{"delta":1}"#.into()),
        id: None,
        retry: None,
        raw: None,
        raw_base64: None,
        dispatch: None,
        received_at: None,
        gap_ms: None,
        forwarded: None,
        forwarded_at: None,
        processed_at: None,
        timing_deferred: None,
        extra: Default::default(),
    }];
    bridge.insert_detail(record);

    let req_default = bridge
        .export_record("rec-export".into(), ExportKind::Request)
        .unwrap();
    // No request number on this synthetic record, so the name starts with the short id.
    assert!(req_default.suggested_name.starts_with("rec-expo_"));
    assert!(
        req_default
            .suggested_name
            .ends_with("_v1-items_request.json")
    );
    let req_val: Value = serde_json::from_slice(&req_default.bytes).unwrap();
    assert_eq!(req_val, json!({ "ok": true }));

    let res_default = bridge
        .export_record("rec-export".into(), ExportKind::Response)
        .unwrap();
    assert!(
        res_default
            .suggested_name
            .ends_with("_v1-items_response.txt")
    );
    assert_eq!(String::from_utf8(res_default.bytes).unwrap(), "plain body");

    bridge
        .settings_update(SettingsUpdate {
            export_include_metadata: Some(true),
            ..Default::default()
        })
        .unwrap();
    let req_meta = bridge
        .export_record("rec-export".into(), ExportKind::Request)
        .unwrap();
    let meta_val: Value = serde_json::from_slice(&req_meta.bytes).unwrap();
    assert_eq!(meta_val["method"], "POST");
    assert_eq!(meta_val["body"], json!({ "ok": true }));

    let (_, bundle_bytes) =
        serialize_rule_bundle(&[new_rule(RuleEditorMode::Scripts, None)]).unwrap();
    let bundle: Value = serde_json::from_slice(&bundle_bytes).unwrap();
    let summary = bridge.rules_import(vec![bundle]).unwrap();
    assert_eq!(
        summary,
        RuleImportSummary {
            breakpoints: 0,
            scripts: 1
        }
    );
    let snap = bridge.snapshot().unwrap();
    assert_eq!(snap.rules.len(), 1);
    assert_eq!(snap.rules[0].enabled, Some(false));
    assert_eq!(snap.rules_revision, 1);
}
