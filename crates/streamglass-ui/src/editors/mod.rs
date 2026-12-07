//! Separate editing windows (Phase 3.2): Breakpoint rules and JavaScript rules
//! (`EditorWindow`, rule table with folders, spec §3.D) and the live Breakpoints window
//! (`PausedWindow`, gate editor with Continue ⌘↵ / Drop, spec §3.C).
//!
//! Persist through `UiBackendBridge::save_rules` / `rules_*_folder` / `resolve_gate` only; the
//! engine validates. Breakpoint `newRule` defaults stages to `["request","response"]`.
//! Gate arrivals open the Paused window via `WindowRegistry::decide` with `focus: false`.

pub mod json_body;
pub mod paused_window;
pub mod rule_bundle;
pub mod rule_editor;
pub mod rule_tree;
pub mod widgets;

pub use json_body::{PreparedJson, editable_body, parse_header_pairs, prepare_json, resolved_body};
pub use paused_window::{
    BodyMode, DecodedBody, EndedGate, GateAction, GateContext, GateDecoder, GateDraft, GateEntry,
    PausedModel, PausedWindow, bridge_gate_decoder, ended_gates, format_wait,
};
pub use rule_bundle::{
    RuleImportNotice, imported_rule_notice, read_rule_bundle_files, serialize_rule_bundle,
};
pub use rule_editor::{
    MatchPreview, MatchSample, RuleDraft, RuleEditorMode, RuleEditorModel, RuleEditorWindow,
    SaveOutcome, evaluate_match_preview, new_rule, rule_shows_script, validate_rule_draft,
};
pub use rule_tree::{
    DropZone, FolderCheckState, FolderForm, Placement, RuleLabel, RuleRow, RuleRowItem, RuleTree,
    RuleTreeEvent, TreeItemKind, TreeKeyCommand, TreeRef, apply_placement, cascade_folder_enabled,
    delete_folder_lifting, drop_placement, duplicate_rule, filter_rule_tree, folder_descendants,
    folder_path, matches_rule_search, move_to_folder, reorder_item, rule_label, rule_rows,
    toggle_stage_list, tree_key_command, upsert_rule,
};
