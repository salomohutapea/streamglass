//! Breakpoint rules and JavaScript rules window (`F/EditorWindow.tsx`, spec §3.D).
//!
//! [`RuleEditorModel`] is the window's state machine, free of GPUI so it is unit tested against
//! [`crate::bridge::MockBridge`]: kind-filtered rules and folders, the search query, the edit
//! draft with its base revision, and every write (rule list `save_rules`, folder
//! `rules_*_folder`). A stale save (`BridgeError::Conflict`, HTTP 409 `revision_conflict`) keeps
//! the draft and raises a conflict banner offering **Reload** (take the newer rule) or **Keep
//! local draft** (rebase onto the newer revision and save again to overwrite).
//!
//! [`RuleEditorWindow`] is the view: header with the "Applies to all connected devices" globe,
//! banners, the searchable [`RuleTree`] browser and the rule form (Name, Folder, URL wildcard,
//! Method, Pause at / Run hooks at stages, Enabled, and for scripts a JavaScript editor with
//! tree-sitter highlighting, hook snippets, the 100 000 character limit and a dirty indicator).
//! While editing in a wide window the tree stays visible on the left (split pane, resizable with
//! the shared [`Splitter`]: drag, ←/→ when focused, double-click to reset) and the edited row is
//! highlighted; windows opened from a captured request show only the form and close after
//! saving, like the original.

use std::collections::HashSet;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::list::ListState;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::select::{SearchableVec, SelectEvent, SelectState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _, WindowExt as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, AppContext as _, ClickEvent, Context, DragMoveEvent, Entity, ExternalPaths,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement, KeyDownEvent,
    MouseDownEvent, ParentElement as _, PathPromptOptions, PromptLevel, Render, Role, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    ease_out_quint, relative,
};
use streamglass_core::{
    CaptureRecord, FolderMutation, Rule, RuleFolder, StateRow, matches_pattern_method,
};

use super::rule_bundle::{imported_rule_notice, read_rule_bundle_files, serialize_rule_bundle};
use super::rule_tree::{
    DropZone, FolderForm, Placement, RuleRow, RuleTree, RuleTreeEvent, TreeItemKind, TreeRef,
    apply_placement, drop_placement, duplicate_rule, filter_rule_tree, folder_path, move_to_folder,
    reorder_item, rule_label, rule_name, set_rule_name, share_label, toggle_stage_list,
    upsert_rule,
};
use super::widgets::{
    banner, bordered_input, bordered_input_invalid, field, field_error, field_hint, footer,
    mono_font, stage_of, window_header_inline,
};
use crate::actions::{self, contexts};
use crate::bridge::{BridgeError, RuleKind, SharedBridge, UiBackendBridge};
use crate::components::editor_support;
use crate::components::splitter::clamp_size;
use crate::components::{
    DialogFooter, DialogFrame, DialogHeader, METHOD_ANY_LABEL, MethodListDelegate, SelectOption,
    Splitter, SplitterAxis, SplitterState, TooltipText as _, cancel_button, menu_button,
    method_input, method_list_state, method_value_from_label, motion, primary_button, select_field,
    select_state, window_drag_root,
};
use crate::state::{StoreEvent, WindowKey};
use crate::theme::{
    ActiveStreamglassTheme, BannerTone, StreamglassPalette, WindowKind, metrics,
    motion as theme_motion, radii, space, typography,
};
use crate::window_manager::{self, CloseReason};

// ===========================================================================
// Constants
// ===========================================================================

/// JavaScript hook snippets, in template order.
pub const SCRIPT_SNIPPETS: [(&str, &str); 3] = [
    (
        "onRequest",
        "async function onRequest(context, url, request) {\n  return request;\n}",
    ),
    (
        "onResponse",
        "async function onResponse(context, url, request, response) {\n  return response;\n}",
    ),
    (
        "onEvent",
        "async function onEvent(context, url, request, event) {\n  return event;\n}",
    ),
];

/// New script rule source (`scriptTemplate`, `F/EditorWindow.tsx:20`).
pub const SCRIPT_TEMPLATE: &str = "async function onRequest(context, url, request) {\n  return request;\n}\n\nasync function onResponse(context, url, request, response) {\n  return response;\n}\n\nasync function onEvent(context, url, request, event) {\n  return event;\n}";

/// Script source limit in characters (`scriptLimit`, engine `validate_rules`).
pub const SCRIPT_LIMIT: usize = 100_000;

/// URL wildcard pattern limit in characters (engine `validate_rules`).
pub const PATTERN_MAX_CHARS: usize = 4096;

/// Maximum number of recent capture rows inspected by the live rule match preview.
pub const MATCH_PREVIEW_CAP: usize = 500;

/// Maximum number of sample URLs shown when expanding the live rule match preview.
pub const MATCH_PREVIEW_SAMPLES: usize = 5;

/// Method suggestions (`<datalist id="http-methods">`).
pub const METHOD_OPTIONS: [&str; 8] = [
    "*", "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS",
];

/// URL wildcard placeholder.
pub const URL_PLACEHOLDER: &str = "*api.example.com/v1/*";

/// Stage checkboxes: engine key and label.
pub const STAGE_OPTIONS: [(&str, &str); 3] = [
    ("request", "Request"),
    ("response", "Response"),
    ("event", "Each SSE event"),
];

const SPLIT_MIN_WIDTH: f32 = 900.0;
/// Detail (form) pane of the split: default, minimum and the room the rule list must keep.
const FORM_PANE_DEFAULT: f32 = 440.0;
const FORM_PANE_MIN: f32 = 300.0;
const LIST_PANE_MIN: f32 = 260.0;
/// Narrower than this, Add rule shows only its icon so the search field keeps a usable width.
const ADD_RULE_LABEL_MIN: f32 = 420.0;

/// Widest the form pane may grow in a window `viewport_width` wide: the list keeps
/// [`LIST_PANE_MIN`], but the form never drops below [`FORM_PANE_MIN`].
pub fn form_pane_max(viewport_width: f32) -> f32 {
    (viewport_width - LIST_PANE_MIN).max(FORM_PANE_MIN)
}

/// Drag payload of the list ⇄ form splitter.
#[derive(Clone, Copy)]
struct FormSplitDrag;

// ===========================================================================
// Mode
// ===========================================================================

/// Which rule set the window edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleEditorMode {
    Breakpoints,
    Scripts,
}

impl RuleEditorMode {
    pub fn kind(self) -> RuleKind {
        match self {
            Self::Breakpoints => RuleKind::Breakpoints,
            Self::Scripts => RuleKind::Scripts,
        }
    }

    /// Folder `kind` string.
    pub fn kind_str(self) -> &'static str {
        match self {
            Self::Breakpoints => "breakpoints",
            Self::Scripts => "scripts",
        }
    }

    pub fn window_kind(self) -> WindowKind {
        match self {
            Self::Breakpoints => WindowKind::Breakpoints,
            Self::Scripts => WindowKind::Scripts,
        }
    }

    pub fn window_key(self, record_id: Option<String>) -> WindowKey {
        match self {
            Self::Breakpoints => WindowKey::Breakpoints { record_id },
            Self::Scripts => WindowKey::Scripts { record_id },
        }
    }

    /// Whether `rule` belongs to this set (`breakpoint === false` marks scripts).
    pub fn owns(self, rule: &Rule) -> bool {
        match self {
            Self::Breakpoints => rule.breakpoint != Some(false),
            Self::Scripts => rule.breakpoint == Some(false),
        }
    }

    /// "Breakpoint rules" / "JavaScript rules", or "New breakpoint" / "New JavaScript rule"
    /// when opened from a captured request.
    pub fn title(self, seeded: bool) -> &'static str {
        match (self, seeded) {
            (Self::Breakpoints, false) => "Breakpoint rules",
            (Self::Scripts, false) => "JavaScript rules",
            (Self::Breakpoints, true) => "New breakpoint",
            (Self::Scripts, true) => "New JavaScript rule",
        }
    }

    pub fn stages_legend(self) -> &'static str {
        match self {
            Self::Breakpoints => "Pause at",
            Self::Scripts => "Run hooks at",
        }
    }

    pub fn search_label(self) -> &'static str {
        match self {
            Self::Breakpoints => "Search breakpoints",
            Self::Scripts => "Search scripts",
        }
    }

    pub fn search_placeholder(self) -> &'static str {
        match self {
            Self::Breakpoints => "Search name, URL, method or stage",
            Self::Scripts => "Search name, URL, method or script",
        }
    }

    pub fn empty_message(self, searching: bool) -> &'static str {
        match (self, searching) {
            (_, true) => "No matching rules. Clear search to show the list.",
            (Self::Breakpoints, false) => "No breakpoints yet",
            (Self::Scripts, false) => "No scripts yet",
        }
    }

    /// `newRule` stage defaults: breakpoints pause at request and response, scripts run on request.
    pub fn default_stages(self) -> Vec<String> {
        match self {
            Self::Breakpoints => vec!["request".into(), "response".into()],
            Self::Scripts => vec!["request".into()],
        }
    }
}

// ===========================================================================
// Pure helpers
// ===========================================================================

/// A fresh random rule id in UUID v4 shape (`crypto.randomUUID()`).
pub fn new_rule_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let word = |salt: u64| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(nanos);
        hasher.write_u64(count);
        hasher.write_u64(salt);
        hasher.finish()
    };
    let (a, b) = (word(1), word(2));
    format!(
        "{:08x}-{:04x}-4{:03x}-{:x}{:03x}-{:012x}",
        a >> 32,
        (a >> 16) & 0xffff,
        a & 0x0fff,
        8 + ((b >> 60) & 0x3),
        (b >> 48) & 0x0fff,
        b & 0xffff_ffff_ffff
    )
}

/// `newRule()`: enabled, `*` pattern and method, mode stage defaults, the script template for
/// script rules, optionally inside a folder.
pub fn new_rule(mode: RuleEditorMode, folder_id: Option<String>) -> Rule {
    let mut rule = Rule {
        id: new_rule_id(),
        pattern: "*".into(),
        method: "*".into(),
        stages: mode.default_stages(),
        script: (mode == RuleEditorMode::Scripts).then(|| SCRIPT_TEMPLATE.to_string()),
        breakpoint: Some(mode == RuleEditorMode::Breakpoints),
        enabled: Some(true),
        order: None,
        folder_id,
        extra: Default::default(),
    };
    set_rule_name(&mut rule, "");
    rule
}

/// A new rule seeded from a captured request's URL and method. Encrypted tunnels cannot seed
/// inspection rules.
pub fn seed_rule(mode: RuleEditorMode, record: &CaptureRecord) -> Result<Rule, String> {
    if record.is_encrypted == Some(true) || record.kind == "tunnel" {
        return Err("Encrypted connections cannot seed inspection rules.".into());
    }
    let mut rule = new_rule(mode, None);
    rule.pattern = record.url.clone();
    rule.method = record.method.clone();
    Ok(rule)
}

/// Append a hook snippet unless the script already defines that hook.
pub fn insert_snippet(script: &str, hook: &str) -> Option<String> {
    let (_, snippet) = SCRIPT_SNIPPETS.iter().find(|(name, _)| *name == hook)?;
    if script.contains(&format!("function {hook}(")) {
        return None;
    }
    let trimmed = script.trim_end();
    Some(if trimmed.is_empty() {
        snippet.to_string()
    } else {
        format!("{trimmed}\n\n{snippet}")
    })
}

/// `1234567` → `1,234,567` (`toLocaleString()` in en-US).
pub fn group_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Whether the script editor is shown for `rule` (Scripts window, or a breakpoint carrying a script).
pub fn rule_shows_script(mode: RuleEditorMode, rule: &Rule, original: Option<&Rule>) -> bool {
    mode == RuleEditorMode::Scripts
        || rule.script.as_deref().is_some_and(|s| !s.is_empty())
        || original
            .and_then(|o| o.script.as_deref())
            .is_some_and(|s| !s.is_empty())
}

/// Check URL wildcard constraints beyond emptiness (engine `validate_rules` 4,096 char limit;
/// the engine accepts any other characters, so the form does not reject more than it does).
pub fn pattern_validation_error(pattern: &str) -> Option<String> {
    let len = pattern.chars().count();
    if len > PATTERN_MAX_CHARS {
        return Some(format!(
            "URL wildcard is {} characters; the limit is {}.",
            group_digits(len),
            group_digits(PATTERN_MAX_CHARS)
        ));
    }
    None
}

/// One matched capture shown in the expandable live match preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchSample {
    pub method: String,
    pub url: String,
}

/// Result of evaluating a draft rule's URL wildcard and method against recent UI captures.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MatchPreview {
    #[default]
    EmptyPattern,
    InvalidPattern(String),
    NoCaptures,
    Matches {
        matched: usize,
        readable: usize,
        encrypted: usize,
        samples: Vec<MatchSample>,
    },
}

/// Format the match preview headline using only readable captures in the denominator.
#[must_use]
pub fn format_match_preview_summary(matched: usize, readable: usize, encrypted: usize) -> String {
    if encrypted > 0 {
        format!("Matches {matched} of {readable} readable ({encrypted} encrypted not checked)")
    } else {
        format!("Matches {matched} of {readable} recent captures")
    }
}

/// Evaluate `pattern` and `method` against the most recent [`MATCH_PREVIEW_CAP`] rows from the UI
/// store using `streamglass_core::matches_pattern_method`.
pub fn evaluate_match_preview(
    pattern: &str,
    method: &str,
    records: &[Arc<StateRow>],
) -> MatchPreview {
    if pattern.trim().is_empty() {
        return MatchPreview::EmptyPattern;
    }
    if let Some(reason) = pattern_validation_error(pattern) {
        return MatchPreview::InvalidPattern(reason);
    }
    if records.is_empty() {
        return MatchPreview::NoCaptures;
    }
    let mut matched = 0usize;
    let mut readable = 0usize;
    let mut encrypted = 0usize;
    let mut samples = Vec::with_capacity(MATCH_PREVIEW_SAMPLES);
    let mut seen: HashSet<(&str, &str)> = HashSet::with_capacity(MATCH_PREVIEW_SAMPLES);
    for row in records.iter().take(MATCH_PREVIEW_CAP) {
        // Opaque encrypted tunnels cannot be intercepted by breakpoints or scripts.
        if row.kind == "tunnel" || row.is_encrypted == Some(true) {
            encrypted += 1;
            continue;
        }
        readable += 1;
        if matches_pattern_method(true, method, pattern, &row.method, &row.url) {
            matched += 1;
            if samples.len() < MATCH_PREVIEW_SAMPLES
                && seen.insert((row.method.as_str(), row.url.as_str()))
            {
                samples.push(MatchSample {
                    method: row.method.clone(),
                    url: row.url.clone(),
                });
            }
        }
    }
    MatchPreview::Matches {
        matched,
        readable,
        encrypted,
        samples,
    }
}

/// Form validation before a save (`saveRule`). The engine validates again.
pub fn validate_rule_draft(mode: RuleEditorMode, rule: &Rule) -> Result<(), String> {
    if rule.pattern.trim().is_empty() || rule.stages.is_empty() {
        return Err("Enter a URL wildcard and select at least one stage.".into());
    }
    if let Some(reason) = pattern_validation_error(&rule.pattern) {
        return Err(reason);
    }
    if mode == RuleEditorMode::Scripts || rule.script.as_deref().is_some_and(|s| !s.is_empty()) {
        let length = rule.script.as_deref().map_or(0, |s| s.chars().count());
        if length > SCRIPT_LIMIT {
            return Err(format!(
                "Script is {} characters; the limit is {}.",
                group_digits(length),
                group_digits(SCRIPT_LIMIT)
            ));
        }
    }
    Ok(())
}

// ===========================================================================
// Model
// ===========================================================================

/// The rule being created or edited.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleDraft {
    pub rule: Rule,
    /// Revision the edit started from; `None` for new rules (saved against the latest).
    pub base_revision: Option<u64>,
    /// The stored rule when editing an existing one.
    pub original: Option<Rule>,
    /// Initial snapshot when the draft opened (equals `original` for existing rules, or the
    /// untouched initial rule for new rules) so untouched new rules do not trigger exit prompts.
    pub baseline: Rule,
}

impl RuleDraft {
    pub fn is_new(&self) -> bool {
        self.original.is_none()
    }

    /// Unsaved changes relative to the draft's starting baseline.
    pub fn is_dirty(&self) -> bool {
        draft_has_edits(self)
    }
}

/// Whether `draft` has user edits compared to its starting state.
#[must_use]
pub fn draft_has_edits(draft: &RuleDraft) -> bool {
    if let Some(original) = &draft.original {
        original != &draft.rule
    } else {
        draft.baseline != draft.rule
    }
}

/// Pending navigation or window exit waiting on the unsaved-changes prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingExit {
    EditRule(String),
    NewRule(Option<String>),
    CancelEdit,
    Close(CloseReason),
}

/// Whether leaving the current draft may proceed immediately or must prompt first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitDecision {
    Proceed,
    Prompt,
}

/// Label of the Add rule button for the list's current width; `None` shows the icon alone.
#[must_use]
pub fn add_rule_label(list_width: f32) -> Option<&'static str> {
    (list_width >= ADD_RULE_LABEL_MIN).then_some("Add rule")
}

/// Whether the form needs its Cancel / Save bar. An unchanged stored rule has nothing to save and
/// is closed with the × in its heading; a form opened from a capture has no heading, so it always
/// keeps the bar.
#[must_use]
pub fn form_footer_visible(draft: &RuleDraft, seeded: bool) -> bool {
    seeded || draft.is_new() || draft.is_dirty()
}

/// Decide whether leaving `editing` requires prompting Save / Discard / Cancel.
#[must_use]
pub fn exit_decision(editing: Option<&RuleDraft>) -> ExitDecision {
    match editing {
        Some(draft) if draft_has_edits(draft) => ExitDecision::Prompt,
        _ => ExitDecision::Proceed,
    }
}

/// Only a completed save lets a pending exit proceed; validation errors, conflicts and failures
/// keep the window and draft open.
#[must_use]
pub fn save_allows_exit(outcome: &SaveOutcome) -> bool {
    matches!(outcome, SaveOutcome::Saved { .. })
}

/// Compute whether `Save rule` is enabled and the tooltip explaining its state.
#[must_use]
pub fn save_button_state(mode: RuleEditorMode, draft: &RuleDraft, busy: bool) -> (bool, String) {
    if busy {
        return (false, "Saving".into());
    }
    if let Err(reason) = validate_rule_draft(mode, &draft.rule) {
        return (false, reason);
    }
    if !draft.is_new() && !draft.is_dirty() {
        return (false, "No changes to save".into());
    }
    (true, "Save rule (⌘S)".into())
}

/// Snapshot of a deleted rule so inline Undo can restore its folder and position.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletedRuleUndo {
    pub rule: Rule,
    pub index: usize,
    pub label: String,
}

/// Restore a deleted rule into `rules`, preserving its original folder (if still present) and
/// list position (`order` and index). Never duplicates an existing id.
pub fn restore_deleted_rule(
    mut rules: Vec<Rule>,
    folders: &[RuleFolder],
    deleted: &DeletedRuleUndo,
) -> Vec<Rule> {
    if rules.iter().any(|r| r.id == deleted.rule.id) {
        return rules;
    }
    let mut rule = deleted.rule.clone();
    if let Some(fid) = &rule.folder_id
        && !folders.iter().any(|f| &f.id == fid)
    {
        rule.folder_id = None;
    }
    let at = deleted.index.min(rules.len());
    rules.insert(at, rule);
    rules
}

/// A stale-write rejection waiting for the user's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevisionConflictState {
    pub message: String,
}

/// Result of [`RuleEditorModel::save_draft`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    /// Written. `close_window` for windows opened from a captured request.
    Saved {
        close_window: bool,
    },
    Invalid(String),
    /// 409: the draft is kept and [`RuleEditorModel::conflict`] is set.
    Conflict(String),
    Failed(String),
}

/// Rules window state (`EditorWindow`), independent of GPUI.
#[derive(Debug, Clone)]
pub struct RuleEditorModel {
    pub mode: RuleEditorMode,
    /// Capture the window was opened from (form-only window that closes after saving).
    pub seed_record_id: Option<String>,
    /// All rules (both kinds), engine order.
    rules: Vec<Rule>,
    /// All folders (both kinds).
    folders: Vec<RuleFolder>,
    revision: u64,
    loaded: bool,
    pub editing: Option<RuleDraft>,
    pub conflict: Option<RevisionConflictState>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub last_deleted: Option<DeletedRuleUndo>,
    pub query: String,
    /// Waiting for the seed capture.
    pub seed_loading: bool,
}

impl RuleEditorModel {
    pub fn new(mode: RuleEditorMode, seed_record_id: Option<String>) -> Self {
        Self {
            mode,
            seed_loading: seed_record_id.is_some(),
            seed_record_id,
            rules: Vec::new(),
            folders: Vec::new(),
            revision: 0,
            loaded: false,
            editing: None,
            conflict: None,
            error: None,
            notice: None,
            last_deleted: None,
            query: String::new(),
        }
    }

    pub fn title(&self) -> &'static str {
        self.mode.title(self.seed_record_id.is_some())
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Take the engine's current rules (store sync). The draft is never touched; a stale draft
    /// surfaces as a conflict on save.
    pub fn apply_snapshot(&mut self, rules: &[Rule], folders: &[RuleFolder], revision: u64) {
        self.rules = rules.to_vec();
        self.folders = folders.to_vec();
        self.revision = revision;
        self.loaded = true;
    }

    /// Whether a store snapshot differs from what the model shows.
    pub fn is_stale(&self, rules: &[Rule], folders: &[RuleFolder], revision: u64) -> bool {
        !self.loaded
            || self.revision != revision
            || self.folders != folders
            || self.rules.len() != rules.len()
    }

    /// Pull the latest rules straight from the engine.
    pub fn refresh(&mut self, bridge: &dyn UiBackendBridge) -> Result<(), BridgeError> {
        let snapshot = bridge.snapshot()?;
        self.apply_snapshot(&snapshot.rules, &snapshot.folders, snapshot.rules_revision);
        Ok(())
    }

    /// Rules of this window's kind, engine order.
    pub fn rules(&self) -> Vec<Rule> {
        self.rules
            .iter()
            .filter(|r| self.mode.owns(r))
            .cloned()
            .collect()
    }

    /// Folders of this window's kind.
    pub fn folders(&self) -> Vec<RuleFolder> {
        self.folders
            .iter()
            .filter(|f| f.kind == self.mode.kind_str())
            .cloned()
            .collect()
    }

    pub fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Table rows for the current query.
    pub fn rows(&self) -> Vec<RuleRow> {
        filter_rule_tree(&self.rules(), &self.folders(), &self.query)
    }

    /// "N of M" for the search field.
    pub fn match_counts(&self, rows: &[RuleRow]) -> (usize, usize) {
        let shown = rows
            .iter()
            .filter(|r| r.kind() == TreeItemKind::Rule)
            .count();
        (shown, self.rules().len())
    }

    // --- draft -------------------------------------------------------------

    /// "Add rule" / "+" on a folder.
    pub fn begin_new(&mut self, folder_id: Option<String>) {
        let rule = new_rule(self.mode, folder_id);
        self.editing = Some(RuleDraft {
            baseline: rule.clone(),
            rule,
            base_revision: None,
            original: None,
        });
        self.error = None;
        self.conflict = None;
    }

    /// Open an existing rule; the edit is based on the current revision.
    pub fn begin_edit(&mut self, id: &str) -> bool {
        let Some(rule) = self.rules().into_iter().find(|r| r.id == id) else {
            return false;
        };
        self.editing = Some(RuleDraft {
            baseline: rule.clone(),
            rule: rule.clone(),
            base_revision: Some(self.revision),
            original: Some(rule),
        });
        self.error = None;
        self.conflict = None;
        true
    }

    /// Seed a new rule from the capture the window was opened from.
    pub fn seed_from_record(&mut self, record: Option<&CaptureRecord>) {
        self.seed_loading = false;
        match record.map(|r| seed_rule(self.mode, r)) {
            Some(Ok(rule)) => {
                self.editing = Some(RuleDraft {
                    baseline: rule.clone(),
                    rule,
                    base_revision: None,
                    original: None,
                })
            }
            Some(Err(error)) => self.error = Some(error),
            None => self.error = Some("The captured request is no longer available.".into()),
        }
    }

    pub fn cancel_edit(&mut self) {
        self.editing = None;
        self.error = None;
        self.conflict = None;
    }

    /// Edit the draft in place.
    pub fn update_draft(&mut self, edit: impl FnOnce(&mut Rule)) {
        if let Some(draft) = self.editing.as_mut() {
            edit(&mut draft.rule);
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.editing.as_ref().is_some_and(RuleDraft::is_dirty)
    }

    /// Write the rule list for this kind. `expected` is the base revision of an edit; list
    /// operations (`None`) write against the latest revision and retry once after a refresh, like
    /// `mutateRules` reading `/api/state` first.
    fn write_rules(
        &mut self,
        bridge: &dyn UiBackendBridge,
        change: &dyn Fn(Vec<Rule>) -> Vec<Rule>,
        expected: Option<u64>,
    ) -> Result<(), BridgeError> {
        self.try_write_rules(bridge, &|rules| Ok(change(rules)), expected)
    }

    fn try_write_rules(
        &mut self,
        bridge: &dyn UiBackendBridge,
        change: &dyn Fn(Vec<Rule>) -> Result<Vec<Rule>, BridgeError>,
        expected: Option<u64>,
    ) -> Result<(), BridgeError> {
        let mut retried = false;
        loop {
            let next = change(self.rules())?;
            match bridge.save_rules(
                self.mode.kind(),
                next.clone(),
                expected.unwrap_or(self.revision),
            ) {
                Ok(revision) => {
                    let mode = self.mode;
                    self.rules.retain(|r| !mode.owns(r));
                    self.rules.extend(next);
                    self.revision = revision;
                    return Ok(());
                }
                Err(BridgeError::Conflict(_)) if expected.is_none() && !retried => {
                    retried = true;
                    self.refresh(bridge)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn report(&mut self, result: Result<(), BridgeError>) -> bool {
        match result {
            Ok(()) => {
                self.error = None;
                true
            }
            Err(error) => {
                self.error = Some(error.to_string());
                false
            }
        }
    }

    /// "Save rule". On a 409 the draft is preserved and [`Self::conflict`] is raised.
    pub fn save_draft(&mut self, bridge: &dyn UiBackendBridge) -> SaveOutcome {
        let Some(draft) = self.editing.clone() else {
            return SaveOutcome::Invalid("Nothing to save.".into());
        };
        if let Err(message) = validate_rule_draft(self.mode, &draft.rule) {
            self.error = Some(message.clone());
            return SaveOutcome::Invalid(message);
        }
        self.error = None;
        self.conflict = None;
        let rule = draft.rule.clone();
        match self.write_rules(
            bridge,
            &|rules| upsert_rule(&rules, &rule),
            draft.base_revision,
        ) {
            Ok(()) => {
                self.editing = None;
                self.notice = None;
                SaveOutcome::Saved {
                    close_window: self.seed_record_id.is_some(),
                }
            }
            Err(BridgeError::Conflict(message)) => {
                self.conflict = Some(RevisionConflictState {
                    message: message.clone(),
                });
                SaveOutcome::Conflict(message)
            }
            Err(error) => {
                let message = error.to_string();
                self.error = Some(message.clone());
                SaveOutcome::Failed(message)
            }
        }
    }

    /// Conflict banner → **Reload**: discard local edits and show the newer stored rule.
    pub fn reload_after_conflict(&mut self, bridge: &dyn UiBackendBridge) -> Result<(), String> {
        self.refresh(bridge).map_err(|e| e.to_string())?;
        self.conflict = None;
        let Some(draft) = self.editing.take() else {
            return Ok(());
        };
        let latest = self.rules().into_iter().find(|r| r.id == draft.rule.id);
        match (draft.original, latest) {
            (Some(_), Some(latest)) => {
                self.editing = Some(RuleDraft {
                    baseline: latest.clone(),
                    rule: latest.clone(),
                    base_revision: Some(self.revision),
                    original: Some(latest),
                });
                self.notice = Some("Reloaded the latest version of this rule.".into());
            }
            (Some(_), None) => self.notice = Some("This rule was deleted elsewhere.".into()),
            (None, _) => self.notice = Some("Discarded the new rule draft.".into()),
        }
        Ok(())
    }

    /// Conflict banner → **Keep local draft**: rebase the draft on the newer revision; the next
    /// save overwrites the newer stored rule.
    pub fn keep_local_after_conflict(
        &mut self,
        bridge: &dyn UiBackendBridge,
    ) -> Result<(), String> {
        self.refresh(bridge).map_err(|e| e.to_string())?;
        self.conflict = None;
        let revision = self.revision;
        if let Some(draft) = self.editing.as_mut() {
            draft.base_revision = Some(revision);
            self.notice =
                Some("Your draft is kept. Save rule to replace the newer version.".into());
        }
        Ok(())
    }

    // --- rule list operations ------------------------------------------------

    pub fn toggle_rule(&mut self, bridge: &dyn UiBackendBridge, id: &str, enabled: bool) -> bool {
        let result = self.write_rules(
            bridge,
            &|rules| {
                rules
                    .into_iter()
                    .map(|mut r| {
                        if r.id == id {
                            r.enabled = Some(enabled);
                        }
                        r
                    })
                    .collect()
            },
            None,
        );
        self.report(result)
    }

    /// Toggle one stage (`"request"`, `"response"`, or `"event"`) on a rule and save through the
    /// engine rule-update path with `rulesRevision` optimistic concurrency. Refuses turning off
    /// the last active stage.
    pub fn toggle_rule_stage(
        &mut self,
        bridge: &dyn UiBackendBridge,
        id: &str,
        stage: &str,
    ) -> bool {
        // The click expresses an intent ("turn this stage on/off") from what the user saw. A
        // conflict retry re-applies that intent to the fresh rule instead of blindly flipping,
        // so a concurrent change to the same stage is never inverted.
        let turn_on = !self
            .rules
            .iter()
            .find(|r| r.id == id)
            .is_some_and(|r| r.stages.iter().any(|s| s == stage));
        let result = self.try_write_rules(
            bridge,
            &|rules| {
                let mut found = false;
                let mut next = Vec::with_capacity(rules.len());
                for mut rule in rules {
                    if rule.id == id {
                        found = true;
                        let active = rule.stages.iter().any(|s| s == stage);
                        if active != turn_on {
                            rule.stages = toggle_stage_list(&rule.stages, stage)
                                .map_err(|msg| BridgeError::Validation(msg.to_string()))?;
                        }
                    }
                    next.push(rule);
                }
                if !found {
                    return Err(BridgeError::NotFound("Rule not found.".into()));
                }
                Ok(next)
            },
            None,
        );
        self.report(result)
    }

    pub fn delete_rule(&mut self, bridge: &dyn UiBackendBridge, id: &str) -> bool {
        let snapshot = self
            .rules()
            .into_iter()
            .enumerate()
            .find(|(_, r)| r.id == id)
            .map(|(index, rule)| DeletedRuleUndo {
                label: rule_label(&rule).label,
                rule,
                index,
            });
        let result = self.write_rules(
            bridge,
            &|rules| rules.into_iter().filter(|r| r.id != id).collect(),
            None,
        );
        let ok = self.report(result);
        if ok {
            self.last_deleted = snapshot;
            if self.editing.as_ref().is_some_and(|d| d.rule.id == id) {
                self.editing = None;
            }
        }
        ok
    }

    /// Restore the last deleted rule (preserving its folder if it still exists and its position)
    /// through the revision-checked rule write.
    pub fn undo_delete_rule(&mut self, bridge: &dyn UiBackendBridge) -> bool {
        let Some(deleted) = self.last_deleted.take() else {
            return false;
        };
        let folders = self.folders();
        let result = self.write_rules(
            bridge,
            &|rules| restore_deleted_rule(rules, &folders, &deleted),
            None,
        );
        let ok = self.report(result);
        if ok {
            self.notice = Some(format!("Restored \"{}\".", deleted.label));
        } else {
            self.last_deleted = Some(deleted);
        }
        ok
    }

    /// Duplicate a rule right after the original; returns the copy's id.
    pub fn duplicate_rule(&mut self, bridge: &dyn UiBackendBridge, id: &str) -> Option<String> {
        let copy = duplicate_rule(&self.rules(), &self.folders(), id, new_rule_id())?;
        let copy_id = copy.id.clone();
        let result = self.write_rules(bridge, &|rules| upsert_rule(&rules, &copy), None);
        self.report(result).then_some(copy_id)
    }

    /// Persist a placement: folders through the folder route, rules through the rule list.
    pub fn apply_tree_placement(
        &mut self,
        bridge: &dyn UiBackendBridge,
        item: &TreeRef,
        placement: Option<Placement>,
    ) -> bool {
        let Some(placement) = placement else {
            return false;
        };
        match item.kind {
            TreeItemKind::Folder => {
                let input = FolderMutation {
                    parent_id: Some(placement.parent_id.clone()),
                    order: Some(placement.order),
                    ..Default::default()
                };
                let result = bridge
                    .rules_update_folder(item.id.clone(), input)
                    .map(|_| ());
                self.folder_result(bridge, result)
            }
            TreeItemKind::Rule => {
                let item = item.clone();
                let result = self.write_rules(
                    bridge,
                    &|mut rules| {
                        let mut folders: Vec<RuleFolder> = Vec::new();
                        apply_placement(&mut rules, &mut folders, &item, &placement);
                        rules
                    },
                    None,
                );
                self.report(result)
            }
        }
    }

    /// Drag and drop.
    pub fn place(
        &mut self,
        bridge: &dyn UiBackendBridge,
        dragged: &TreeRef,
        target: &TreeRef,
        zone: DropZone,
    ) -> bool {
        let placement = drop_placement(&self.rules(), &self.folders(), dragged, target, zone);
        self.apply_tree_placement(bridge, dragged, placement)
    }

    /// ⌥↑ / ⌥↓.
    pub fn step(&mut self, bridge: &dyn UiBackendBridge, item: &TreeRef, direction: i32) -> bool {
        let placement = reorder_item(&self.rules(), &self.folders(), item, direction);
        self.apply_tree_placement(bridge, item, placement)
    }

    /// "Move to ▸".
    pub fn move_to(
        &mut self,
        bridge: &dyn UiBackendBridge,
        item: &TreeRef,
        folder: Option<&str>,
    ) -> bool {
        let placement = move_to_folder(&self.rules(), &self.folders(), item, folder);
        self.apply_tree_placement(bridge, item, placement)
    }

    // --- folders ---------------------------------------------------------------

    fn folder_result(
        &mut self,
        bridge: &dyn UiBackendBridge,
        result: Result<(), BridgeError>,
    ) -> bool {
        let result = result.and_then(|()| self.refresh(bridge));
        self.report(result)
    }

    /// Inline folder form: create (top level or inside a folder) or rename.
    pub fn save_folder(&mut self, bridge: &dyn UiBackendBridge, form: &FolderForm) -> bool {
        let name = form.name.trim().to_string();
        if name.is_empty() {
            self.error = Some("Enter a folder name.".into());
            return false;
        }
        let result = match &form.id {
            Some(id) => bridge
                .rules_update_folder(
                    id.clone(),
                    FolderMutation {
                        name: Some(name),
                        ..Default::default()
                    },
                )
                .map(|_| ()),
            None => bridge
                .rules_create_folder(FolderMutation {
                    name: Some(name),
                    kind: Some(self.mode.kind_str().into()),
                    parent_id: form.parent_id.clone().map(Some),
                    ..Default::default()
                })
                .map(|_| ()),
        };
        self.folder_result(bridge, result)
    }

    /// Tri-state folder checkbox; the engine cascades to everything below the folder.
    pub fn toggle_folder(&mut self, bridge: &dyn UiBackendBridge, id: &str, enabled: bool) -> bool {
        let result = bridge
            .rules_update_folder(
                id.into(),
                FolderMutation {
                    enabled: Some(enabled),
                    ..Default::default()
                },
            )
            .map(|_| ());
        self.folder_result(bridge, result)
    }

    /// Expand / collapse: shown at once, the saved state follows.
    pub fn expand_folder(
        &mut self,
        bridge: &dyn UiBackendBridge,
        id: &str,
        expanded: bool,
    ) -> bool {
        if let Some(folder) = self.folders.iter_mut().find(|f| f.id == id) {
            folder.expanded = Some(expanded);
        }
        let result = bridge
            .rules_update_folder(
                id.into(),
                FolderMutation {
                    expanded: Some(expanded),
                    ..Default::default()
                },
            )
            .map(|_| ());
        self.folder_result(bridge, result)
    }

    /// Delete a folder (after confirmation); its rules and folders move up one level.
    pub fn delete_folder(&mut self, bridge: &dyn UiBackendBridge, id: &str) -> bool {
        let result = bridge.rules_delete_folder(id.into());
        self.folder_result(bridge, result)
    }

    pub fn folder_name(&self, id: &str) -> Option<String> {
        self.folders
            .iter()
            .find(|f| f.id == id)
            .map(|f| f.name.clone())
    }
}

// ===========================================================================
// View
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormField {
    Name,
    Pattern,
    Method,
    Script,
}

struct SharePickerState {
    selected: HashSet<String>,
    saving: bool,
    closing: bool,
    error: Option<String>,
}

/// Breakpoint rules / JavaScript rules window.
pub struct RuleEditorWindow {
    model: RuleEditorModel,
    bridge: SharedBridge,
    tree: Entity<RuleTree>,
    search: Entity<InputState>,
    name_input: Entity<InputState>,
    pattern_input: Entity<InputState>,
    method_input: Entity<InputState>,
    method_list: Entity<ListState<MethodListDelegate>>,
    folder_select: Entity<SelectState<SearchableVec<SelectOption>>>,
    folder_select_searchable: bool,
    folder_select_subscription: Subscription,
    script_editor: Entity<EditorState>,
    loading_inputs: bool,
    unsaved_prompt_open: bool,
    /// The draft last shown in the split pane, so the pane keeps its content while it slides
    /// closed. Display only: saving and the unsaved-changes checks use `model.editing`.
    pane_draft: Option<RuleDraft>,
    share_picker: Option<SharePickerState>,
    preview_records: Arc<Vec<Arc<StateRow>>>,
    preview: MatchPreview,
    preview_loading: bool,
    preview_expanded: bool,
    preview_generation: u64,
    preview_task: Option<Task<()>>,
    busy: bool,
    seen_import_notice: u64,
    /// Width of the detail pane in the split (anchored to the right edge).
    form_split: SplitterState,
    form_split_focus: FocusHandle,
    form_scroll: ScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for RuleEditorWindow {
    fn focus_handle(&self, _cx: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RuleEditorWindow {
    /// Open the rules window for `mode`; `seed_capture_id` seeds a new rule from that capture's
    /// URL and method and makes this a form-only window.
    pub fn new(
        mode: RuleEditorMode,
        seed_capture_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = crate::store(cx);
        let bridge = crate::bridge(cx);
        let mut model = RuleEditorModel::new(mode, seed_capture_id.clone());
        let initial_notice = (seed_capture_id.is_none())
            .then(|| store.read(cx).rule_import_notice(mode.kind()))
            .flatten();
        let seen_import_notice = initial_notice.map_or(0, |n| n.id);
        let initial_records = {
            let snapshot = &store.read(cx).snapshot;
            model.apply_snapshot(&snapshot.rules, &snapshot.folders, snapshot.rules_revision);
            Arc::clone(&snapshot.records)
        };
        if let Some(notice) = initial_notice {
            model.notice = Some(imported_rule_notice(mode.kind(), notice.count));
        }
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(mode.search_placeholder()));
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("Optional name"));
        let pattern_input = cx.new(|cx| InputState::new(window, cx).placeholder(URL_PLACEHOLDER));
        let method_input = cx.new(|cx| InputState::new(window, cx).placeholder(METHOD_ANY_LABEL));
        let method_list = method_list_state(&method_input, window, cx);
        let initial_folders = model.folders();
        let folder_select_searchable = initial_folders.len() > 8;
        let folder_options = Self::build_folder_options(&initial_folders);
        let folder_select = select_state(
            folder_options,
            Some(gpui_kit::component::IndexPath::default()),
            folder_select_searchable,
            window,
            cx,
        );
        let folder_select_subscription = Self::subscribe_folder_select(&folder_select, window, cx);
        let script_editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("javascript")
                .line_number(true)
                // Electron's CodeMirror shows no fold chevrons; soft wrap keeps long lines inside
                // the (resizable, sometimes narrow) pane instead of clipping them at the border.
                .folding(false)
                .searchable(true)
                .replaceable(true)
                .scroll_bounce(false)
                .scroll_beyond_last_line(Some(0))
                .soft_wrap(true)
                .context_menu(true)
        });
        let tree = cx.new(|cx| RuleTree::new(window, cx));

        let mut subscriptions = vec![
            cx.subscribe_in(&tree, window, Self::on_tree_event),
            cx.subscribe_in(
                &search,
                window,
                |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.model.query = input.read(cx).value().to_string();
                        this.refresh_tree(cx);
                    }
                },
            ),
            cx.observe_in(&store, window, |this, store, window, cx| {
                let mut changed = false;
                {
                    let snapshot = &store.read(cx).snapshot;
                    if this.model.is_stale(
                        &snapshot.rules,
                        &snapshot.folders,
                        snapshot.rules_revision,
                    ) {
                        let (rules, folders, revision) = (
                            snapshot.rules.clone(),
                            snapshot.folders.clone(),
                            snapshot.rules_revision,
                        );
                        this.model.apply_snapshot(&rules, &folders, revision);
                        changed = true;
                    }
                }
                let kind = this.model.mode.kind();
                if this.model.seed_record_id.is_none()
                    && let Some(notice) = store.read(cx).rule_import_notice(kind)
                    && notice.id > this.seen_import_notice
                {
                    this.seen_import_notice = notice.id;
                    this.model.query.clear();
                    this.search
                        .update(cx, |input, cx| input.set_value("", window, cx));
                    this.model.notice = Some(imported_rule_notice(kind, notice.count));
                    changed = true;
                    let store = store.clone();
                    cx.defer_in(window, move |_this, _window, cx| {
                        store.update(cx, |s, _| s.dismiss_rule_import_notice(kind, notice.id));
                    });
                }
                let latest_records = Arc::clone(&store.read(cx).snapshot.records);
                let records_changed = !Arc::ptr_eq(&this.preview_records, &latest_records);
                if records_changed {
                    this.preview_records = latest_records;
                    if this.model.editing.is_some() {
                        this.schedule_match_preview(false, cx);
                    }
                }
                if changed {
                    this.sync_folder_select(window, cx);
                    this.refresh_tree(cx);
                    window.set_window_title(this.model.title());
                }
            }),
        ];
        for (input, field) in [
            (&name_input, FormField::Name),
            (&pattern_input, FormField::Pattern),
            (&method_input, FormField::Method),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        if this.loading_inputs {
                            return;
                        }
                        let value = input.read(cx).value().to_string();
                        this.on_field_change(field, value, cx);
                    }
                    InputEvent::PressEnter { .. } => {
                        if let Some(draft) = this.model.editing.as_ref() {
                            let (can_save, _) =
                                save_button_state(this.model.mode, draft, this.busy);
                            if can_save {
                                this.save(window, cx);
                            }
                        }
                    }
                    _ => {}
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &script_editor,
            window,
            |this, editor, event: &InputEvent, _window, cx| {
                if !this.loading_inputs && matches!(event, InputEvent::Change) {
                    let value = editor.read(cx).value().to_string();
                    this.on_field_change(FormField::Script, value, cx);
                }
            },
        ));
        subscriptions.push(editor_support::observe_editor_search(
            &script_editor,
            window,
            cx,
        ));

        if let Some(notice) = initial_notice {
            cx.defer_in(window, move |this, _window, cx| {
                let kind = this.model.mode.kind();
                crate::store(cx).update(cx, |s, _| s.dismiss_rule_import_notice(kind, notice.id));
            });
        }

        let view = cx.entity().downgrade();
        window_manager::register_close_guard(
            window.window_handle(),
            move |reason, window, cx| {
                view.upgrade()
                    .is_none_or(|v| v.update(cx, |this, cx| this.guard_close(reason, window, cx)))
            },
            cx,
        );

        window.set_window_title(model.title());
        let mut this = Self {
            model,
            bridge,
            tree,
            search,
            name_input,
            pattern_input,
            method_input,
            method_list,
            folder_select,
            folder_select_searchable,
            folder_select_subscription,
            script_editor,
            loading_inputs: false,
            unsaved_prompt_open: false,
            pane_draft: None,
            share_picker: None,
            preview_records: initial_records,
            preview: MatchPreview::EmptyPattern,
            preview_loading: false,
            preview_expanded: false,
            preview_generation: 0,
            preview_task: None,
            busy: false,
            seen_import_notice,
            form_split: SplitterState::new(
                SplitterAxis::Vertical,
                FORM_PANE_DEFAULT,
                FORM_PANE_MIN,
                form_pane_max(zoom::logical(window.viewport_size().width)),
            )
            .inverted(),
            form_split_focus: cx.focus_handle(),
            form_scroll: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.load_draft_into_inputs(window, cx);
        if this.model.editing.is_some() {
            this.schedule_match_preview(true, cx);
        }
        this.refresh_tree(cx);
        if let Some(id) = seed_capture_id {
            let bridge = this.bridge.clone();
            let task = cx
                .background_executor()
                .spawn(async move { bridge.get_record_detail(id).ok().flatten() });
            cx.spawn_in(window, async move |this, cx| {
                let record = task.await;
                let _ = this.update_in(cx, |this, window, cx| {
                    this.model.seed_from_record(record.as_ref());
                    this.load_draft_into_inputs(window, cx);
                    this.refresh_preview_records(cx);
                    this.schedule_match_preview(true, cx);
                    this.refresh_tree(cx);
                });
            })
            .detach();
        }
        this
    }

    fn build_folder_options(folders: &[RuleFolder]) -> Vec<SelectOption> {
        let mut options = Vec::with_capacity(folders.len() + 1);
        options.push(SelectOption::new("Top level", ""));
        for folder in folders {
            options.push(SelectOption::new(
                folder_path(folders, &folder.id),
                folder.id.clone(),
            ));
        }
        options
    }

    fn subscribe_folder_select(
        select: &Entity<SelectState<SearchableVec<SelectOption>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<SelectOption>>, _window, cx| {
                if this.loading_inputs {
                    return;
                }
                if let SelectEvent::Confirm(Some(value)) = event {
                    let folder = (!value.is_empty()).then(|| value.clone());
                    this.model.update_draft(|rule| rule.folder_id = folder);
                    cx.notify();
                }
            },
        )
    }

    fn sync_folder_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folders = self.model.folders();
        let searchable = folders.len() > 8;
        let options = Self::build_folder_options(&folders);
        let selected = self
            .model
            .editing
            .as_ref()
            .and_then(|d| d.rule.folder_id.clone())
            .filter(|id| folders.iter().any(|f| &f.id == id))
            .unwrap_or_default();
        self.loading_inputs = true;
        if searchable != self.folder_select_searchable {
            let selected_ix = options
                .iter()
                .position(|opt| opt.value == selected)
                .map(|row| gpui_kit::component::IndexPath::default().row(row));
            let select = select_state(options, selected_ix, searchable, window, cx);
            self.folder_select_subscription = Self::subscribe_folder_select(&select, window, cx);
            self.folder_select = select;
            self.folder_select_searchable = searchable;
        } else {
            self.folder_select.update(cx, |state, cx| {
                state.set_items(SearchableVec::new(options), window, cx);
                state.set_selected_value(&selected, window, cx);
            });
        }
        self.loading_inputs = false;
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): select a rule exactly as a
    /// tree-row click does.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_begin_edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.begin_edit(id, window, cx);
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): press Cancel in the form.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cancel(window, cx);
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): change the list selection.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_select(&mut self, input: crate::state::SelectionInput, cx: &mut Context<Self>) {
        self.tree
            .update(cx, |tree, cx| tree.harness_select(input, cx));
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): edit the draft in place.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_edit_draft(&mut self, edit: impl FnOnce(&mut Rule), cx: &mut Context<Self>) {
        self.model.update_draft(edit);
        cx.notify();
    }

    /// The model (tests, window layer).
    pub fn model(&self) -> &RuleEditorModel {
        &self.model
    }

    pub fn mode(&self) -> RuleEditorMode {
        self.model.mode
    }

    fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let rows = self.model.rows();
        let folders = self.model.folders();
        let searching = self.model.searching();
        let empty = self.model.mode.empty_message(searching);
        self.tree.update(cx, |tree, cx| {
            tree.set_data(rows, folders, searching, empty, cx)
        });
        self.sync_editing_row(cx);
        cx.notify();
    }

    /// Tell the tree which stored rule is open in the detail pane so its row stays highlighted
    /// (a new, unsaved rule highlights nothing).
    fn sync_editing_row(&mut self, cx: &mut Context<Self>) {
        let id = self
            .model
            .editing
            .as_ref()
            .filter(|draft| !draft.is_new())
            .map(|draft| draft.rule.id.clone());
        self.tree.update(cx, |tree, cx| tree.set_editing(id, cx));
    }

    fn load_draft_into_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.model.editing.clone() else {
            return;
        };
        let rule = draft.rule;
        let name = rule_name(&rule).unwrap_or("").to_string();
        let method_display = if rule.method.trim().is_empty() || rule.method.trim() == "*" {
            String::new()
        } else {
            rule.method.clone()
        };
        self.loading_inputs = true;
        self.name_input
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.pattern_input.update(cx, |input, cx| {
            input.set_value(rule.pattern.clone(), window, cx)
        });
        self.method_input
            .update(cx, |input, cx| input.set_value(method_display, window, cx));
        let script = rule.script.clone().unwrap_or_default();
        self.script_editor
            .update(cx, |editor, cx| editor.set_value(script, window, cx));
        self.loading_inputs = false;
        self.sync_folder_select(window, cx);
    }

    fn refresh_preview_records(&mut self, cx: &Context<Self>) {
        self.preview_records = Arc::clone(&crate::store(cx).read(cx).snapshot.records);
    }

    fn schedule_match_preview(&mut self, immediate: bool, cx: &mut Context<Self>) {
        let Some(draft) = self.model.editing.as_ref() else {
            self.preview_task = None;
            self.preview_loading = false;
            return;
        };
        let pattern = draft.rule.pattern.clone();
        let method = draft.rule.method.clone();
        if pattern.trim().is_empty() {
            self.preview_task = None;
            self.preview_loading = false;
            self.preview = MatchPreview::EmptyPattern;
            cx.notify();
            return;
        }
        if let Some(reason) = pattern_validation_error(&pattern) {
            self.preview_task = None;
            self.preview_loading = false;
            self.preview = MatchPreview::InvalidPattern(reason);
            cx.notify();
            return;
        }
        if self.preview_records.is_empty() {
            self.preview_task = None;
            self.preview_loading = false;
            self.preview = MatchPreview::NoCaptures;
            cx.notify();
            return;
        }

        self.preview_generation = self.preview_generation.wrapping_add(1);
        let generation = self.preview_generation;
        self.preview_loading = true;
        let records = Arc::clone(&self.preview_records);
        self.preview_task = Some(cx.spawn(async move |this, cx| {
            if !immediate {
                cx.background_executor()
                    .timer(Duration::from_millis(theme_motion::SEARCH_DEBOUNCE_MS))
                    .await;
            }
            let result = cx
                .background_spawn(
                    async move { evaluate_match_preview(&pattern, &method, &records) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.preview_generation != generation {
                    return;
                }
                this.preview_loading = false;
                this.preview_task = None;
                this.preview = result;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn on_field_change(&mut self, field: FormField, value: String, cx: &mut Context<Self>) {
        self.model.update_draft(|rule| match field {
            FormField::Name => set_rule_name(rule, &value),
            FormField::Pattern => rule.pattern = value,
            FormField::Method => rule.method = method_value_from_label(&value),
            FormField::Script => rule.script = Some(value),
        });
        if matches!(field, FormField::Pattern | FormField::Method) {
            self.schedule_match_preview(false, cx);
        } else {
            cx.notify();
        }
    }

    fn is_split_mode(&self, window: &Window) -> bool {
        self.model.seed_record_id.is_none()
            && zoom::logical(window.viewport_size().width) >= SPLIT_MIN_WIDTH
    }

    fn begin_new(&mut self, folder: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.request_exit(PendingExit::NewRule(folder), window, cx);
    }

    fn begin_new_now(
        &mut self,
        folder: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model.begin_new(folder);
        self.preview_expanded = false;
        self.tree.update(cx, |tree, cx| tree.close_folder_form(cx));
        self.load_draft_into_inputs(window, cx);
        self.refresh_preview_records(cx);
        self.schedule_match_preview(true, cx);
        self.sync_editing_row(cx);
        self.focus_first_field(window, cx);
        cx.notify();
    }

    fn begin_edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .model
            .editing
            .as_ref()
            .is_some_and(|d| !d.is_new() && d.rule.id == id)
        {
            return;
        }
        self.request_exit(PendingExit::EditRule(id.to_string()), window, cx);
    }

    fn begin_edit_now(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let should_focus = !self.is_split_mode(window);
        if self.model.begin_edit(id) {
            self.preview_expanded = false;
            self.load_draft_into_inputs(window, cx);
            self.refresh_preview_records(cx);
            self.schedule_match_preview(true, cx);
            self.sync_editing_row(cx);
            if should_focus {
                self.focus_first_field(window, cx);
            }
        }
        cx.notify();
    }

    fn focus_first_field(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.name_input
            .update(cx, |input, cx| input.focus(window, cx));
    }

    /// Split / list mode: close the draft and show the list again. Seeded (form-only) windows have
    /// nothing to go back to, so Cancel closes the window.
    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let exit = if self.model.seed_record_id.is_some() {
            PendingExit::Close(CloseReason::Window)
        } else {
            PendingExit::CancelEdit
        };
        self.request_exit(exit, window, cx);
    }

    fn cancel_edit_now(&mut self, cx: &mut Context<Self>) {
        self.model.cancel_edit();
        self.preview_task = None;
        self.preview_loading = false;
        self.preview_expanded = false;
        self.sync_editing_row(cx);
        cx.notify();
    }

    fn perform_exit(&mut self, exit: PendingExit, window: &mut Window, cx: &mut Context<Self>) {
        match exit {
            PendingExit::EditRule(id) => self.begin_edit_now(&id, window, cx),
            PendingExit::NewRule(folder) => self.begin_new_now(folder, window, cx),
            PendingExit::CancelEdit => self.cancel_edit_now(cx),
            PendingExit::Close(reason) => window_manager::resume_close(reason, window, cx),
        }
    }

    fn guard_close(
        &mut self,
        reason: CloseReason,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if exit_decision(self.model.editing.as_ref()) == ExitDecision::Proceed {
            return true;
        }
        self.prompt_unsaved_exit(PendingExit::Close(reason), window, cx);
        false
    }

    fn request_exit(&mut self, exit: PendingExit, window: &mut Window, cx: &mut Context<Self>) {
        if exit_decision(self.model.editing.as_ref()) == ExitDecision::Proceed {
            self.perform_exit(exit, window, cx);
            return;
        }
        self.prompt_unsaved_exit(exit, window, cx);
    }

    fn prompt_unsaved_exit(
        &mut self,
        exit: PendingExit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.unsaved_prompt_open {
            return;
        }
        self.unsaved_prompt_open = true;
        let receiver = window.prompt(
            PromptLevel::Warning,
            "Save changes to this rule?",
            Some("Your edits will be lost if you don't save."),
            &["Save", "Discard", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let answer = receiver.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.unsaved_prompt_open = false;
                match answer {
                    Ok(0) => this.save_and_exit(exit, window, cx),
                    Ok(1)
                        if matches!(&exit, PendingExit::Close(reason)
                            if window_manager::quits_app(*reason, cx)) =>
                    {
                        // Another window can still cancel the quit, so keep the draft.
                        window_manager::approve_quit_discard(window, cx);
                        this.perform_exit(exit, window, cx);
                    }
                    Ok(1) => {
                        this.model.cancel_edit();
                        this.preview_task = None;
                        this.preview_loading = false;
                        this.preview_expanded = false;
                        this.sync_editing_row(cx);
                        this.perform_exit(exit, window, cx);
                    }
                    _ if matches!(exit, PendingExit::Close(CloseReason::Quit)) => {
                        window_manager::cancel_quit(cx);
                    }
                    _ => {}
                }
            });
        })
        .detach();
    }

    fn nudge_form_split(&mut self, delta: f32, window: &Window, cx: &mut Context<Self>) {
        if !self.form_split_focus.is_focused(window) {
            return;
        }
        self.form_split.max = form_pane_max(zoom::logical(window.viewport_size().width));
        self.form_split.nudge(delta);
        cx.notify();
    }

    fn on_form_split_move(
        &mut self,
        event: &DragMoveEvent<FormSplitDrag>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.form_split.max = form_pane_max(zoom::logical(window.viewport_size().width));
        if !self.form_split.is_dragging() {
            self.form_split.begin(event.event.position);
        }
        if self.form_split.update(event.event.position).is_some() {
            cx.notify();
        }
    }

    fn commit_form_split(&mut self, cx: &mut Context<Self>) {
        if self.form_split.end().is_some() {
            cx.notify();
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_inner(None, window, cx);
    }

    fn save_and_exit(&mut self, exit: PendingExit, window: &mut Window, cx: &mut Context<Self>) {
        self.save_inner(Some(exit), window, cx);
    }

    fn save_inner(
        &mut self,
        after_exit: Option<PendingExit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(submitted) = self.model.editing.clone() else {
            return;
        };
        if let Err(reason) = validate_rule_draft(self.model.mode, &submitted.rule) {
            self.model.error = Some(reason);
            cx.notify();
            return;
        }
        self.run_model_operation(
            window,
            cx,
            RuleEditorModel::save_draft,
            move |this, model, outcome, window, cx| {
                let unchanged = this.model.editing.as_ref() == Some(&submitted);
                if unchanged {
                    this.model.editing = model.editing;
                    this.model.conflict = model.conflict;
                    this.model.notice = model.notice;
                    if save_allows_exit(&outcome) {
                        if let Some(exit) = after_exit {
                            this.perform_exit(exit, window, cx);
                        } else if matches!(outcome, SaveOutcome::Saved { close_window: true }) {
                            window_manager::resume_close(CloseReason::Window, window, cx);
                        }
                    }
                } else if save_allows_exit(&outcome)
                    && let Some(draft) = this.model.editing.as_mut()
                    && draft.rule.id == submitted.rule.id
                {
                    draft.original = Some(submitted.rule.clone());
                    draft.baseline = submitted.rule;
                    draft.base_revision = Some(model.revision);
                }
            },
        );
    }

    fn run_model_operation<T: Send + 'static>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        operation: impl FnOnce(&mut RuleEditorModel, &dyn UiBackendBridge) -> T + Send + 'static,
        finish: impl FnOnce(&mut Self, RuleEditorModel, T, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.tree.update(cx, |tree, cx| tree.set_saving(true, cx));
        let bridge = self.bridge.clone();
        let mut model = self.model.clone();
        let task = cx.background_executor().spawn(async move {
            let result = operation(&mut model, bridge.as_ref());
            (model, result)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (model, result) = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.tree.update(cx, |tree, cx| tree.set_saving(false, cx));
                if model.revision >= this.model.revision {
                    this.model
                        .apply_snapshot(&model.rules, &model.folders, model.revision);
                }
                this.model.error.clone_from(&model.error);
                finish(this, model, result, window, cx);
                this.sync_folder_select(window, cx);
                this.refresh_tree(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn on_tree_event(
        &mut self,
        _tree: &Entity<RuleTree>,
        event: &RuleTreeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            RuleTreeEvent::Edit(id) => self.begin_edit(id, window, cx),
            RuleTreeEvent::ShareRules(ids) => self.share_rules(ids, window, cx),
            // Only the Share button depends on it.
            RuleTreeEvent::SelectionChanged => {
                cx.notify();
                return;
            }
            RuleTreeEvent::DeleteFolder(id) => self.confirm_delete_folder(id.clone(), window, cx),
            RuleTreeEvent::AddRule(folder) => self.begin_new(folder.clone(), window, cx),
            event => {
                let event = event.clone();
                self.run_model_operation(
                    window,
                    cx,
                    move |model, bridge| {
                        let mut focus = None;
                        let mut close_folder = false;
                        let mut updated_rule = None;
                        match event {
                            RuleTreeEvent::ToggleRule { id, enabled } => {
                                model.toggle_rule(bridge, &id, enabled);
                            }
                            RuleTreeEvent::ToggleRuleStage { id, stage } => {
                                if model.toggle_rule_stage(bridge, &id, stage) {
                                    updated_rule = model.rules().into_iter().find(|r| r.id == id);
                                }
                            }
                            RuleTreeEvent::ToggleFolder { id, enabled } => {
                                model.toggle_folder(bridge, &id, enabled);
                            }
                            RuleTreeEvent::Expand { id, expanded } => {
                                model.expand_folder(bridge, &id, expanded);
                            }
                            RuleTreeEvent::DuplicateRule(id) => {
                                focus = model.duplicate_rule(bridge, &id).map(TreeRef::rule);
                            }
                            RuleTreeEvent::DeleteRule(id) => {
                                return (
                                    None,
                                    false,
                                    None,
                                    model.delete_rule(bridge, &id).then_some(id),
                                );
                            }
                            RuleTreeEvent::Place {
                                dragged,
                                target,
                                zone,
                            } => {
                                model.place(bridge, &dragged, &target, zone);
                            }
                            RuleTreeEvent::MoveTo { item, folder } => {
                                model.move_to(bridge, &item, folder.as_deref());
                            }
                            RuleTreeEvent::Step { item, direction } => {
                                focus = model.step(bridge, &item, direction).then_some(item);
                            }
                            RuleTreeEvent::SaveFolder(form) => {
                                close_folder = model.save_folder(bridge, &form);
                            }
                            _ => {}
                        }
                        (focus, close_folder, updated_rule, None)
                    },
                    |this, model, (focus, close_folder, updated_rule, deleted_id), window, cx| {
                        if let Some(deleted_id) = deleted_id {
                            this.model.last_deleted = model.last_deleted;
                            if this
                                .model
                                .editing
                                .as_ref()
                                .is_some_and(|d| d.rule.id == deleted_id)
                            {
                                this.model.editing = None;
                                this.sync_editing_row(cx);
                            }
                        }
                        if let Some(updated) = updated_rule
                            && let Some(draft) = this.model.editing.as_mut()
                            && draft.rule.id == updated.id
                            && !draft.is_dirty()
                        {
                            draft.rule = updated.clone();
                            draft.baseline = updated.clone();
                            draft.original = Some(updated);
                            draft.base_revision = Some(model.revision);
                        }
                        if let Some(item) = focus {
                            this.refresh_tree(cx);
                            this.tree
                                .update(cx, |tree, cx| tree.focus_row(item, window, cx));
                        }
                        if close_folder {
                            this.tree.update(cx, |tree, cx| tree.close_folder_form(cx));
                        }
                    },
                );
            }
        }
        self.refresh_tree(cx);
    }

    fn confirm_delete_folder(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let name = self
            .model
            .folder_name(&id)
            .unwrap_or_else(|| "folder".into());
        let this = cx.entity().downgrade();
        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let this = this.clone();
            let id = id.clone();
            alert
                .title(SharedString::from(format!("Delete the folder {name}?")))
                .description(SharedString::from(
                    "Its rules and folders move up one level. Nothing inside is deleted.",
                ))
                .ok_text("Delete folder")
                .ok_variant(ButtonVariant::Danger)
                .show_cancel(true)
                .on_ok(move |_, window, cx| {
                    let id = id.clone();
                    let _ = this.update(cx, |this, cx| {
                        this.run_model_operation(
                            window,
                            cx,
                            move |model, bridge| model.delete_folder(bridge, &id),
                            |_, _, _, _, _| {},
                        );
                    });
                    true
                })
        });
    }

    fn resolve_conflict(&mut self, keep_local: bool, window: &mut Window, cx: &mut Context<Self>) {
        let editing = self.model.editing.clone();
        self.run_model_operation(
            window,
            cx,
            move |model, bridge| {
                if keep_local {
                    model.keep_local_after_conflict(bridge)
                } else {
                    model.reload_after_conflict(bridge)
                }
            },
            move |this, model, result, window, cx| match result {
                Ok(()) if this.model.editing == editing => {
                    this.model.editing = model.editing;
                    this.model.conflict = model.conflict;
                    this.model.notice = model.notice;
                    if !keep_local {
                        this.load_draft_into_inputs(window, cx);
                        this.refresh_preview_records(cx);
                        this.schedule_match_preview(true, cx);
                    }
                }
                Ok(()) => {}
                Err(error) => this.model.error = Some(error),
            },
        );
    }

    fn undo_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_model_operation(
            window,
            cx,
            RuleEditorModel::undo_delete_rule,
            |this, model, _ok, _window, _cx| {
                this.model.last_deleted = model.last_deleted;
                this.model.notice = model.notice;
            },
        );
    }

    fn toggle_stage(&mut self, stage: &'static str, checked: bool, cx: &mut Context<Self>) {
        self.model.update_draft(|rule| {
            rule.stages.retain(|s| s != stage);
            if checked {
                rule.stages.push(stage.into());
            }
        });
        cx.notify();
    }

    fn insert_hook(&mut self, hook: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.script_editor.read(cx).value().to_string();
        if let Some(next) = insert_snippet(&current, hook) {
            self.loading_inputs = true;
            self.script_editor
                .update(cx, |editor, cx| editor.set_value(next.clone(), window, cx));
            self.loading_inputs = false;
            self.model.update_draft(|rule| rule.script = Some(next));
        }
        cx.notify();
    }

    // --- rendering ---------------------------------------------------------------

    fn render_banners(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut banners = Vec::new();
        if let Some(conflict) = &self.model.conflict {
            banners.push(
                banner(
                    BannerTone::Warn,
                    format!("{} These rules changed elsewhere while you edited. Reload the latest version, or keep your draft and save again to replace it.", conflict.message),
                    vec![
                        Button::new("conflict-reload")
                            .label("Reload")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.resolve_conflict(false, window, cx)))
                            .into_any_element(),
                        Button::new("conflict-keep")
                            .label("Keep local draft")
                            .primary()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.resolve_conflict(true, window, cx)))
                            .into_any_element(),
                    ],
                    palette,
                )
                .into_any_element(),
            );
        }
        if let Some(error) = &self.model.error {
            banners.push(
                banner(
                    BannerTone::Error,
                    error.clone(),
                    vec![
                        Button::new("error-dismiss")
                            .label("Dismiss")
                            .small()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.model.error = None;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ],
                    palette,
                )
                .into_any_element(),
            );
        }
        if let Some(deleted) = &self.model.last_deleted {
            let busy = self.busy;
            banners.push(
                banner(
                    BannerTone::Info,
                    format!("Deleted \"{}\".", deleted.label),
                    vec![
                        Button::new("undo-delete-rule")
                            .label("Undo")
                            .small()
                            .primary()
                            .disabled(busy)
                            .when(!busy, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.undo_delete(window, cx)
                            }))
                            .into_any_element(),
                        Button::new("undo-delete-dismiss")
                            .label("Dismiss")
                            .small()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.model.last_deleted = None;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ],
                    palette,
                )
                .into_any_element(),
            );
        }
        if let Some(notice) = &self.model.notice {
            banners.push(
                banner(
                    BannerTone::Info,
                    notice.clone(),
                    vec![
                        Button::new("notice-dismiss")
                            .label("Dismiss")
                            .small()
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.model.notice = None;
                                cx.notify();
                            }))
                            .into_any_element(),
                    ],
                    palette,
                )
                .into_any_element(),
            );
        }
        banners
    }

    /// Everything that acts on the list sits above it: New folder, Import, Share and Add rule.
    fn render_list_actions(&self, list_width: f32, cx: &mut Context<Self>) -> AnyElement {
        let disabled = !self.model.is_loaded() || self.model.seed_loading;
        let share_disabled = disabled || self.model.rules().is_empty();
        let selected = self.tree.read(cx).selected_rules();
        let add_label = add_rule_label(list_width);
        let share_tooltip = if selected.is_empty() {
            "Share rules (⌘-click or ⇧-click to select several)"
        } else {
            "Save the selected rules as one .sgrules file"
        };
        let share = Button::new("share-rules")
            .icon(Icon::new(IconName::Share2))
            .tooltip(share_tooltip)
            .disabled(share_disabled)
            .when(!share_disabled, |b| b.cursor_pointer());
        let share = if selected.is_empty() {
            share.accessibility_label("Share rules").on_click(
                cx.listener(|this, _: &ClickEvent, _window, cx| this.open_share_picker(cx)),
            )
        } else {
            share
                .label(match add_label {
                    Some(_) => share_label(selected.len()),
                    None => selected.len().to_string(),
                })
                .accessibility_label(share_label(selected.len()))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.share_rules(&selected, window, cx)
                }))
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .child(
                Button::new("new-folder")
                    .icon(Icon::new(IconName::FolderPlus))
                    .accessibility_label("New folder")
                    .tooltip("New folder")
                    .disabled(disabled)
                    .when(!disabled, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.model.error = None;
                        this.tree.update(cx, |tree, cx| {
                            tree.open_folder_form(
                                FolderForm {
                                    id: None,
                                    parent_id: None,
                                    name: String::new(),
                                },
                                window,
                                cx,
                            )
                        });
                    })),
            )
            .child(
                Button::new("import-rules")
                    .icon(Icon::new(IconName::FileInput))
                    .accessibility_label("Import rules")
                    .tooltip("Import .sgrules or .json rule files")
                    .disabled(disabled)
                    .when(!disabled, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.import_via_picker(window, cx)
                    })),
            )
            .child(share)
            .child(
                Button::new("add-rule")
                    .primary()
                    .icon(Icon::new(IconName::Plus))
                    .accessibility_label("Add rule")
                    .when_some(add_label, |b, label| b.label(label))
                    .when(add_label.is_none(), |b| b.tooltip("Add rule"))
                    .disabled(disabled)
                    .when(!disabled, |b| b.cursor_pointer())
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.begin_new(None, window, cx)
                    })),
            )
            .into_any_element()
    }

    fn render_browser(
        &self,
        list_width: f32,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rows = self.model.rows();
        let (shown, total) = self.model.match_counts(&rows);
        let searching = self.model.searching();
        let muted = Hsla::from(palette.muted);
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .px(px(space::LG))
                    .py(px(space::MD))
                    .border_b_1()
                    .border_color(Hsla::from(palette.line_subtle))
                    .child(
                        div()
                            .key_context(contexts::LIST_SEARCH)
                            .on_action(cx.listener(
                                |this, _: &actions::ClearListSearch, window, cx| {
                                    this.search
                                        .update(cx, |input, cx| input.set_value("", window, cx));
                                    this.model.query.clear();
                                    this.refresh_tree(cx);
                                },
                            ))
                            .flex_1()
                            .min_w_0()
                            .child(bordered_input(
                                Input::new(&self.search)
                                    .aria_label(self.model.mode.search_label())
                                    .prefix(
                                        Icon::new(IconName::Search)
                                            .size(px(14.0))
                                            .text_color(muted),
                                    )
                                    .cleanable(true),
                                palette,
                            )),
                    )
                    // `ListSearch` only shows "N of M" while a query is typed.
                    .when(searching, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .px(px(space::SM))
                                .h(px(metrics::BADGE_HEIGHT))
                                .flex()
                                .items_center()
                                .rounded(px(radii::PILL))
                                .bg(Hsla::from(palette.raised))
                                .border_1()
                                .border_color(Hsla::from(palette.line))
                                .text_size(px(typography::H3))
                                .text_color(muted)
                                .child(format!("{shown} of {total}")),
                        )
                    })
                    .child(self.render_list_actions(list_width, cx)),
            )
            .child(div().flex_1().min_h_0().child(self.tree.clone()))
            .into_any_element()
    }

    fn render_match_preview(
        &self,
        palette: &StreamglassPalette,
        mono: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = Hsla::from(palette.muted);
        let hover_bg = Hsla::from(palette.hover);
        let loading_badge = self.preview_loading.then(|| {
            Spinner::new()
                .icon(Icon::new(IconName::LoaderCircle))
                .color(Hsla::from(palette.accent))
                .with_size(px(12.0))
        });
        match &self.preview {
            MatchPreview::EmptyPattern => div()
                .flex_none()
                .px(px(space::MD))
                .py(px(space::SM))
                .rounded(px(radii::INPUT))
                .border_1()
                .border_color(Hsla::from(palette.line))
                .bg(Hsla::from(palette.raised))
                .flex()
                .items_center()
                .gap(px(space::SM))
                .text_size(px(typography::H3))
                .text_color(muted)
                .child(Icon::new(IconName::Info).size(px(12.0)).text_color(muted))
                .child("Enter a URL wildcard to preview matches against recent captures.")
                .into_any_element(),
            MatchPreview::InvalidPattern(reason) => {
                let danger = Hsla::from(palette.danger);
                div()
                    .flex_none()
                    .px(px(space::MD))
                    .py(px(space::SM))
                    .rounded(px(radii::INPUT))
                    .border_1()
                    .border_color(Hsla::from(palette.danger.mix(palette.line, 45.0)))
                    .bg(Hsla::from(palette.danger.mix(palette.bg, 10.0)))
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .text_size(px(typography::H3))
                    .text_color(danger)
                    .child(
                        Icon::new(IconName::CircleAlert)
                            .size(px(12.0))
                            .text_color(danger),
                    )
                    .child(reason.clone())
                    .into_any_element()
            }
            MatchPreview::NoCaptures => div()
                .flex_none()
                .px(px(space::MD))
                .py(px(space::SM))
                .rounded(px(radii::INPUT))
                .border_1()
                .border_color(Hsla::from(palette.line))
                .bg(Hsla::from(palette.raised))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(space::SM))
                .text_size(px(typography::H3))
                .text_color(muted)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .child(
                            Icon::new(IconName::ListFilter)
                                .size(px(12.0))
                                .text_color(muted),
                        )
                        .child("No recent captures to test against."),
                )
                .children(loading_badge)
                .into_any_element(),
            MatchPreview::Matches {
                matched,
                readable,
                encrypted,
                samples,
            } => {
                let can_expand = !samples.is_empty();
                let expanded = can_expand && self.preview_expanded;
                let dot_color = if *matched > 0 {
                    Hsla::from(palette.q_get)
                } else {
                    muted
                };
                let summary_text = format_match_preview_summary(*matched, *readable, *encrypted);
                let sample_count_label = format!(
                    "{} sample{}",
                    samples.len(),
                    if samples.len() == 1 { "" } else { "s" }
                );
                let header = div()
                    .id("match-preview-toggle")
                    .px(px(space::MD))
                    .py(px(space::SM))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::MD))
                    .when(can_expand, |d| {
                        d.role(Role::Button)
                            .aria_label(if expanded {
                                "Hide sample matching URLs"
                            } else {
                                "Show sample matching URLs"
                            })
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover_bg))
                            .tab_index(0)
                            .tooltip_text(if expanded {
                                "Hide sample matching URLs"
                            } else {
                                "Show sample matching URLs"
                            })
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.preview_expanded = !this.preview_expanded;
                                cx.notify();
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _w, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    cx.stop_propagation();
                                    this.preview_expanded = !this.preview_expanded;
                                    cx.notify();
                                }
                            }))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .min_w_0()
                            .child(
                                div()
                                    .size(px(6.0))
                                    .flex_none()
                                    .rounded(px(radii::PILL))
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(typography::H3))
                                    .text_color(if *matched > 0 {
                                        Hsla::from(palette.text_secondary)
                                    } else {
                                        muted
                                    })
                                    .child(summary_text),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .children(loading_badge)
                            .when(can_expand, |d| {
                                d.text_size(px(typography::CELL_TIME))
                                    .text_color(muted)
                                    .child(sample_count_label)
                                    .child(
                                        Icon::new(if expanded {
                                            IconName::ChevronDown
                                        } else {
                                            IconName::ChevronRight
                                        })
                                        .size(px(12.0))
                                        .text_color(muted),
                                    )
                            }),
                    );

                let mut card = div()
                    .flex_none()
                    .overflow_hidden()
                    .rounded(px(radii::INPUT))
                    .border_1()
                    .border_color(Hsla::from(palette.line))
                    .bg(Hsla::from(palette.raised))
                    .flex()
                    .flex_col()
                    .child(header);

                if expanded {
                    let mut list = div()
                        .flex()
                        .flex_col()
                        .gap(px(space::XS))
                        .px(px(space::MD))
                        .py(px(space::SM))
                        .border_t_1()
                        .border_color(Hsla::from(palette.line_subtle))
                        .bg(Hsla::from(palette.panel));
                    for (idx, sample) in samples.iter().enumerate() {
                        let method = sample.method.clone();
                        let url = sample.url.clone();
                        let method_color = Hsla::from(palette.method_color(&method));
                        list = list.child(
                            div()
                                .id(("match-preview-sample", idx))
                                .flex()
                                .items_center()
                                .gap(px(space::SM))
                                .min_w_0()
                                .tooltip_text(url.clone())
                                .child(
                                    div()
                                        .w(px(54.0))
                                        .flex_none()
                                        .font_family(mono.clone())
                                        .text_size(px(typography::CELL_TIME))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(method_color)
                                        .truncate()
                                        .child(method),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_family(mono.clone())
                                        .text_size(px(typography::CELL_TIME))
                                        .text_color(Hsla::from(palette.text_secondary))
                                        .child(url),
                                ),
                        );
                    }
                    if *matched > samples.len() {
                        list = list.child(
                            div()
                                .pt(px(space::XXS))
                                .text_size(px(typography::CELL_TIME))
                                .text_color(muted)
                                .child(format!(
                                    "Showing {} sample URL{} ({matched} total matches)",
                                    samples.len(),
                                    if samples.len() == 1 { "" } else { "s" }
                                )),
                        );
                    }
                    card = card.child(list);
                }
                card.into_any_element()
            }
        }
    }

    fn render_form(&self, palette: &StreamglassPalette, cx: &mut Context<Self>) -> AnyElement {
        let Some(draft) = self.model.editing.as_ref().or(self.pane_draft.as_ref()) else {
            return div().into_any_element();
        };
        let rule = draft.rule.clone();
        let mode = self.model.mode;
        let seeded = self.model.seed_record_id.is_some();

        let mono = mono_font(cx);

        let line_strong = Hsla::from(palette.control_border);
        let input_fill = Hsla::from(palette.input);
        let muted = Hsla::from(palette.muted);
        let hover_bg = Hsla::from(palette.hover);

        let pattern_error = if rule.pattern.trim().is_empty() {
            Some("Enter a URL wildcard.".to_string())
        } else {
            pattern_validation_error(&rule.pattern)
        };
        let pattern_invalid = pattern_error.is_some();
        let stages_invalid = rule.stages.is_empty();

        // Floating component `Select` — opens over the form with search when there are > 8 folders.
        let folder_picker = select_field(
            "folder-picker",
            &self.folder_select,
            "Top level",
            None,
            palette,
        )
        .accessibility_label("Folder");

        // Floating `Input::list` combo box — keeps free typing and stores `*` for any.
        let method_control = div().font_family(mono.clone()).child(
            method_input(&self.method_input, &self.method_list, palette).aria_label("HTTP method"),
        );

        // `<fieldset><legend>`: bordered group with the legend notched into the top border.
        // Put the legend on an unbordered outer wrapper at top(0) so GPUI doesn't clip `.top(-9)`.
        let stages = div()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .child(
                div()
                    .relative()
                    .pt(px(space::MD))
                    .child(
                        div()
                            .px(px(space::XL))
                            .pt(px(space::XL))
                            .pb(px(space::LG))
                            .rounded(px(radii::INPUT))
                            .border_1()
                            .border_color(if stages_invalid {
                                Hsla::from(palette.danger)
                            } else {
                                line_strong
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_x(px(space::XL))
                                    .gap_y(px(space::MD))
                                    .children(STAGE_OPTIONS.iter().map(|(key, label)| {
                                        let key: &'static str = key;
                                        let stage_color =
                                            Hsla::from(palette.stage_color(stage_of(key)));
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(space::SM))
                                            .child(
                                                div()
                                                    .size(px(6.0))
                                                    .flex_none()
                                                    .rounded(px(radii::PILL))
                                                    .bg(stage_color),
                                            )
                                            .child(
                                                Checkbox::new(SharedString::from(format!(
                                                    "stage-{key}"
                                                )))
                                                .small()
                                                .label(*label)
                                                .checked(rule.stages.iter().any(|s| s == key))
                                                .cursor_pointer()
                                                .on_click(cx.listener(
                                                    move |this, checked: &bool, _w, cx| {
                                                        this.toggle_stage(key, *checked, cx)
                                                    },
                                                )),
                                            )
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(0.0))
                            .left(px(space::LG))
                            .px(px(space::XS))
                            .bg(Hsla::from(palette.panel))
                            .text_size(px(typography::BASE))
                            .font_weight(FontWeight::MEDIUM)
                            .line_height(px(16.0))
                            .text_color(if stages_invalid {
                                Hsla::from(palette.danger)
                            } else {
                                Hsla::from(palette.text_secondary)
                            })
                            .child(mode.stages_legend()),
                    ),
            )
            .when(stages_invalid, |col| {
                col.child(field_error("Select at least one stage.", palette))
            });

        let enabled_hint = match mode {
            RuleEditorMode::Breakpoints => "Pause matching traffic while capture is active",
            RuleEditorMode::Scripts => "Run hooks on matching traffic while capture is active",
        };
        let enabled = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(space::MD))
            .px(px(space::LG))
            .py(px(space::MD))
            .rounded(px(radii::INPUT))
            .border_1()
            .border_color(Hsla::from(palette.line))
            .bg(Hsla::from(palette.raised))
            .child(
                Checkbox::new("rule-enabled")
                    .small()
                    .label("Enabled")
                    .checked(rule.is_enabled())
                    .cursor_pointer()
                    .on_click(cx.listener(|this, checked: &bool, _w, cx| {
                        let checked = *checked;
                        this.model.update_draft(|rule| rule.enabled = Some(checked));
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(typography::H3))
                    .text_color(muted)
                    .child(enabled_hint),
            );

        let form_heading = if draft.is_new() {
            match mode {
                RuleEditorMode::Breakpoints => "New breakpoint".to_string(),
                RuleEditorMode::Scripts => "New script".to_string(),
            }
        } else {
            rule_label(&rule).label
        };
        let form_header = (!seeded).then(|| {
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(space::MD))
                .pb(px(space::LG))
                .border_b_1()
                .border_color(Hsla::from(palette.line_subtle))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .min_w_0()
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(typography::H2))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(Hsla::from(palette.text))
                                .child(form_heading),
                        )
                        .when(!rule.is_enabled(), |row| {
                            row.child(crate::components::pill("Disabled", palette.muted, palette))
                        }),
                )
                .child(
                    div()
                        .id("close-rule-form")
                        .role(Role::Button)
                        .aria_label("Close editor")
                        .flex_none()
                        .size(px(metrics::CONTROL_SM))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(radii::BADGE))
                        .cursor_pointer()
                        .hover(move |s| s.bg(hover_bg))
                        .active(|s| s.opacity(0.75))
                        .tooltip_text("Close editor")
                        .on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| this.cancel(window, cx)),
                        )
                        .child(
                            Icon::new(IconName::X)
                                .size(px(metrics::ICON_MD))
                                .text_color(muted),
                        ),
                )
        });

        let pattern_field = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .child(field(
                "URL wildcard",
                div()
                    .font_family(mono.clone())
                    .child(bordered_input_invalid(
                        Input::new(&self.pattern_input)
                            .small()
                            .aria_label("URL wildcard"),
                        pattern_invalid,
                        palette,
                    )),
                palette,
            ))
            .child(if let Some(err) = pattern_error {
                field_error(err, palette)
            } else {
                field_hint("Use * as a wildcard (e.g. *api.example.com/v1/*)", palette)
            });

        let match_preview = self.render_match_preview(palette, &mono, cx);

        let mut form = div()
            .id("rule-form")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.form_scroll)
            .flex()
            .flex_col()
            .gap(px(space::XL))
            .p(px(space::XL))
            .bg(Hsla::from(palette.panel))
            .children(form_header)
            .child(
                field(
                    "Name",
                    bordered_input(
                        Input::new(&self.name_input).small().aria_label("Rule name"),
                        palette,
                    ),
                    palette,
                )
                .flex_none(),
            )
            .child(field("Folder", folder_picker, palette).flex_none())
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(px(space::MD))
                            .child(div().w(px(132.0)).flex_none().child(field(
                                "Method",
                                method_control,
                                palette,
                            )))
                            .child(pattern_field),
                    )
                    .child(match_preview),
            )
            .child(stages.flex_none())
            .child(div().flex_none().child(enabled));

        if rule_shows_script(mode, &rule, draft.original.as_ref()) {
            let length = rule.script.as_deref().map_or(0, |s| s.chars().count());
            let script_over_limit = length > SCRIPT_LIMIT;
            let count_color = if script_over_limit {
                Hsla::from(palette.danger)
            } else if length > (SCRIPT_LIMIT * 4) / 5 {
                Hsla::from(palette.q_warn)
            } else {
                muted
            };
            // Floating component dropdown menu for inserting lifecycle hook templates.
            let script_source = rule.script.clone().unwrap_or_default();
            let editor_weak = cx.entity().downgrade();
            let hook_button = menu_button("insert-hook", "Insert hook", palette)
                .dropdown_caret(true)
                .tooltip("Insert a lifecycle hook template")
                .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                    for (hook, _) in SCRIPT_SNIPPETS.iter() {
                        let hook: &'static str = hook;
                        let present = script_source.contains(&format!("function {hook}("));
                        let editor = editor_weak.clone();
                        menu = menu.item(
                            PopupMenuItem::new(hook)
                                .checked(present)
                                .disabled(present)
                                .on_click(move |_, window, cx| {
                                    let _ = editor.update(cx, |this, cx| {
                                        this.insert_hook(hook, window, cx);
                                    });
                                }),
                        );
                    }
                    menu
                });
            // The editor fills whatever height is left under the other fields (min 220px) and
            // soft-wraps, so lines never run into the border at any pane width.
            form = form.child(
                div()
                    .flex_1()
                    .min_h(px(220.0))
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(space::MD))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(space::MD))
                                    .child(
                                        div()
                                            .text_size(px(typography::BASE))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(Hsla::from(palette.text_secondary))
                                            .child("JavaScript"),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono.clone())
                                            .text_size(px(typography::CELL_TIME))
                                            .text_color(count_color)
                                            .child(format!(
                                                "{} / {}",
                                                group_digits(length),
                                                group_digits(SCRIPT_LIMIT)
                                            )),
                                    ),
                            )
                            .child(hook_button),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(180.0))
                            .relative()
                            .overflow_hidden()
                            .rounded(px(radii::INPUT))
                            .border_1()
                            .border_color(if script_over_limit {
                                Hsla::from(palette.danger)
                            } else {
                                line_strong
                            })
                            .bg(input_fill)
                            .font_family(mono.clone())
                            .pr(px(space::SM))
                            .child(
                                editor_support::wrap_editor(
                                    &self.script_editor,
                                    Editor::new(&self.script_editor)
                                        .h(relative(1.0))
                                        .bordered(false)
                                        .aria_label("JavaScript"),
                                    Some(self.form_scroll.clone()),
                                )
                                .h_full(),
                            ),
                    )
                    .when(script_over_limit, |d| {
                        d.child(field_error(
                            format!(
                                "Script is {} characters; the limit is {}.",
                                group_digits(length),
                                group_digits(SCRIPT_LIMIT)
                            ),
                            palette,
                        ))
                    }),
            );
        }
        let body = motion::fade_in(
            form,
            SharedString::from(format!("rule-form-content-{}", rule.id)),
            theme_motion::CONTENT_SWAP_MS,
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(Hsla::from(palette.panel))
            .child(div().flex_1().min_h_0().child(body))
            .when(form_footer_visible(draft, seeded), |pane| {
                pane.child(self.render_form_footer(draft, palette, cx))
            })
            .into_any_element()
    }

    fn render_form_footer(
        &self,
        draft: &RuleDraft,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dirty = draft.is_dirty();
        let busy = self.busy;
        let (can_save, save_tooltip) = save_button_state(self.model.mode, draft, busy);
        footer(palette)
            .when(dirty, |f| {
                f.child(
                    div()
                        .mr_auto()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .text_size(px(typography::H3))
                        .text_color(Hsla::from(palette.q_warn))
                        .child(
                            div()
                                .size(px(7.0))
                                .rounded(px(radii::PILL))
                                .bg(Hsla::from(palette.q_warn)),
                        )
                        .child("Unsaved changes"),
                )
            })
            .child(cancel_button(
                "cancel",
                cx.listener(|this, _: &ClickEvent, window, cx| this.cancel(window, cx)),
            ))
            .child(
                primary_button(
                    "save-rule",
                    if busy { "Saving" } else { "Save rule" },
                    !can_save,
                    cx.listener(|this, _: &ClickEvent, window, cx| this.save(window, cx)),
                )
                .tooltip(save_tooltip),
            )
            .into_any_element()
    }

    fn export_rules(
        &mut self,
        rules: Vec<Rule>,
        from_picker: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if rules.is_empty() {
            return;
        }
        let (filename, bytes) = match serialize_rule_bundle(&rules) {
            Ok(pair) => pair,
            Err(error) => {
                if from_picker {
                    if let Some(picker) = self.share_picker.as_mut() {
                        picker.error = Some(error);
                    }
                } else {
                    self.model.error = Some(error);
                }
                cx.notify();
                return;
            }
        };
        if from_picker && let Some(picker) = self.share_picker.as_mut() {
            picker.saving = true;
            picker.error = None;
            cx.notify();
        }
        cx.spawn_in(window, async move |this, cx| {
            let directory = std::env::var_os("HOME")
                .map(|home| {
                    let dl = PathBuf::from(&home).join("Downloads");
                    if dl.is_dir() { dl } else { PathBuf::from(home) }
                })
                .unwrap_or_else(|| PathBuf::from("."));
            let Ok(receiver) =
                cx.update(|_, cx| cx.prompt_for_new_path(&directory, Some(&filename)))
            else {
                let _ = this.update(cx, |this, cx| {
                    if from_picker && let Some(picker) = this.share_picker.as_mut() {
                        picker.saving = false;
                    }
                    cx.notify();
                });
                return;
            };
            let path = match receiver.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) => {
                    let _ = this.update(cx, |this, cx| {
                        if from_picker && let Some(picker) = this.share_picker.as_mut() {
                            picker.saving = false;
                        }
                        cx.notify();
                    });
                    return;
                }
                Ok(Err(err)) => {
                    let msg = err.to_string();
                    let _ = this.update(cx, |this, cx| {
                        if from_picker {
                            if let Some(picker) = this.share_picker.as_mut() {
                                picker.saving = false;
                                picker.error = Some(msg);
                            }
                        } else {
                            this.model.error = Some(msg);
                        }
                        cx.notify();
                    });
                    return;
                }
                Err(err) => {
                    let msg = err.to_string();
                    let _ = this.update(cx, |this, cx| {
                        if from_picker {
                            if let Some(picker) = this.share_picker.as_mut() {
                                picker.saving = false;
                                picker.error = Some(msg);
                            }
                        } else {
                            this.model.error = Some(msg);
                        }
                        cx.notify();
                    });
                    return;
                }
            };
            let background = cx.background_executor().clone();
            let written = background
                .spawn(async move { std::fs::write(&path, &bytes) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                match written {
                    Ok(()) => {
                        if from_picker {
                            this.dismiss_share_picker(window, cx);
                        }
                    }
                    Err(error) => {
                        let msg = error.to_string();
                        if from_picker {
                            if let Some(picker) = this.share_picker.as_mut() {
                                picker.saving = false;
                                picker.error = Some(msg);
                            }
                        } else {
                            this.model.error = Some(msg);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Save the given rules, in list order, as one `.sgrules` file.
    fn share_rules(&mut self, ids: &[String], window: &mut Window, cx: &mut Context<Self>) {
        let rules: Vec<Rule> = self
            .model
            .rules()
            .into_iter()
            .filter(|rule| ids.contains(&rule.id))
            .collect();
        self.model.error = None;
        self.export_rules(rules, false, window, cx);
    }

    fn open_share_picker(&mut self, cx: &mut Context<Self>) {
        self.model.error = None;
        self.share_picker = Some(SharePickerState {
            selected: HashSet::new(),
            saving: false,
            closing: false,
            error: None,
        });
        cx.notify();
    }

    fn dismiss_share_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.share_picker.as_mut() else {
            return;
        };
        if picker.saving || picker.closing {
            return;
        }
        picker.closing = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(theme_motion::EXIT_MS))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.share_picker.as_ref().is_some_and(|p| p.closing) {
                    this.share_picker = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_share_rule(&mut self, id: &str, checked: bool, cx: &mut Context<Self>) {
        let Some(picker) = self.share_picker.as_mut() else {
            return;
        };
        if picker.saving {
            return;
        }
        if checked {
            picker.selected.insert(id.to_string());
        } else {
            picker.selected.remove(id);
        }
        cx.notify();
    }

    fn toggle_share_all(&mut self, cx: &mut Context<Self>) {
        let rules = self.model.rules();
        let Some(picker) = self.share_picker.as_mut() else {
            return;
        };
        if picker.saving {
            return;
        }
        let all_selected =
            !rules.is_empty() && rules.iter().all(|r| picker.selected.contains(&r.id));
        if all_selected {
            picker.selected.clear();
        } else {
            picker.selected = rules.into_iter().map(|r| r.id).collect();
        }
        cx.notify();
    }

    fn confirm_share_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected_ids = match self.share_picker.as_ref() {
            Some(picker) if !picker.saving && !picker.selected.is_empty() => {
                picker.selected.clone()
            }
            _ => return,
        };
        let rules: Vec<Rule> = self
            .model
            .rules()
            .into_iter()
            .filter(|r| selected_ids.contains(&r.id))
            .collect();
        self.export_rules(rules, true, window, cx);
    }

    fn import_via_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.model.error = None;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Import rules".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = this.update_in(cx, |this, window, cx| this.import_paths(paths, window, cx));
            }
        })
        .detach();
    }

    fn import_paths(&mut self, paths: Vec<PathBuf>, window: &mut Window, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        let bridge = self.bridge.clone();
        cx.spawn_in(window, async move |this, cx| {
            let background = cx.background_executor().clone();
            let result = background
                .spawn(async move {
                    let bundles =
                        read_rule_bundle_files(&paths).map_err(BridgeError::Validation)?;
                    let summary = bridge.rules_import(bundles)?;
                    let snapshot = bridge.snapshot()?;
                    Ok::<_, BridgeError>((summary, snapshot))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((summary, snapshot)) => {
                    let kind = this.model.mode.kind();
                    let count = match kind {
                        RuleKind::Breakpoints => summary.breakpoints,
                        RuleKind::Scripts => summary.scripts,
                    };
                    let store = crate::store(cx);
                    let notice_id = store.update(cx, |s, cx| {
                        let events = s.apply_event(crate::bridge::UiEvent::StateUpdated(Box::new(
                            snapshot.clone(),
                        )));
                        for event in events {
                            cx.emit(event);
                        }
                        for route in s.report_rule_import(&summary, Some(kind)) {
                            cx.emit(StoreEvent::RouteRequested(route));
                        }
                        let id = s
                            .rule_import_notice(kind)
                            .map_or(this.seen_import_notice, |n| n.id);
                        if count > 0 {
                            s.dismiss_rule_import_notice(kind, id);
                        }
                        cx.notify();
                        id
                    });
                    this.model.apply_snapshot(
                        &snapshot.rules,
                        &snapshot.folders,
                        snapshot.rules_revision,
                    );
                    this.model.error = None;
                    if count > 0 {
                        this.seen_import_notice = notice_id;
                        this.model.query.clear();
                        this.search
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.model.notice = Some(imported_rule_notice(kind, count));
                    }
                    this.refresh_tree(cx);
                }
                Err(error) => {
                    this.model.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn render_share_picker(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let picker = self.share_picker.as_ref()?;
        let rules = self.model.rules();
        let mono = mono_font(cx);
        let hover_bg = Hsla::from(palette.hover);
        let all_selected =
            !rules.is_empty() && rules.iter().all(|r| picker.selected.contains(&r.id));
        let saving = picker.saving;
        let closing = picker.closing;
        let selected_empty = picker.selected.is_empty();
        let mut list = div()
            .id("share-rules-list")
            .max_h(px(280.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(space::XXS))
            .rounded(px(radii::INPUT))
            .border_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.input.to_hsla())
            .p(px(space::SM));
        for (idx, rule) in rules.iter().enumerate() {
            let id = rule.id.clone();
            let summary = rule_label(rule);
            let checked = picker.selected.contains(&id);
            let pattern_hint = format!("{} · {}", rule.method, rule.pattern);
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::MD))
                    .px(px(space::SM))
                    .py(px(space::XS))
                    .rounded(px(radii::BADGE))
                    .hover(move |s| s.bg(hover_bg))
                    .child(
                        div().flex_1().min_w_0().child(
                            Checkbox::new(SharedString::from(format!("share-rule-{idx}")))
                                .label(summary.label)
                                .checked(checked)
                                .when(!saving, |c| c.cursor_pointer())
                                .on_click(cx.listener(move |this, next: &bool, _w, cx| {
                                    this.toggle_share_rule(&id, *next, cx);
                                })),
                        ),
                    )
                    .child(
                        div()
                            .max_w(px(200.0))
                            .truncate()
                            .font_family(mono.clone())
                            .text_size(px(typography::H3))
                            .text_color(palette.muted.to_hsla())
                            .child(pattern_hint),
                    ),
            );
        }
        let body = div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .px(px(space::XL))
            .py(px(space::LG))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::MD))
                    .child(
                        div()
                            .text_size(px(typography::H3))
                            .text_color(palette.muted.to_hsla())
                            .child(format!("{} selected", picker.selected.len())),
                    )
                    .child(
                        Button::new("share-toggle-all")
                            .small()
                            .label(if all_selected {
                                "Clear selection"
                            } else {
                                "Select all"
                            })
                            .disabled(saving || rules.is_empty())
                            .when(!saving && !rules.is_empty(), |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.toggle_share_all(cx)
                            })),
                    ),
            )
            .child(list)
            .children(
                picker
                    .error
                    .as_ref()
                    .map(|e| field_error(e.clone(), palette)),
            );
        let dialog = DialogFrame::new(480.0, palette)
            .id("share-rules-dialog")
            .closing(closing)
            .child(
                DialogHeader::new("Share rules", palette)
                    .message("The file includes URL patterns and JavaScript source."),
            )
            .child(body)
            .child(
                DialogFooter::new(palette)
                    .child(
                        Button::new("share-cancel")
                            .label("Cancel")
                            .disabled(saving || closing)
                            .when(!saving && !closing, |b| b.cursor_pointer())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.dismiss_share_picker(window, cx);
                            })),
                    )
                    .child(primary_button(
                        "share-confirm",
                        if saving { "Sharing" } else { "Share" },
                        saving || closing || selected_empty,
                        cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.confirm_share_picker(window, cx)
                        }),
                    )),
            );
        Some(
            div()
                .id("share-rules-overlay")
                .absolute()
                .inset_0()
                .child(crate::components::dialog_backdrop(
                    "share-rules-backdrop",
                    palette,
                    closing,
                    cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        this.dismiss_share_picker(window, cx);
                    }),
                ))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(px(space::XL))
                        .child(dialog),
                )
                .into_any_element(),
        )
    }
}

impl Render for RuleEditorWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let editing = self.model.editing.is_some();
        let seeded = self.model.seed_record_id.is_some();
        let viewport_width = zoom::logical(window.viewport_size().width);
        let wide = viewport_width >= SPLIT_MIN_WIDTH;
        let split_edit = editing && !seeded && wide;
        let title = self.model.title();

        // The detail pane slides open and closed; reopening mid-close reverses from where it is.
        let pane_policy = if split_edit {
            Transition::new(Duration::from_millis(theme_motion::SIDEBAR_MS)).ease(ease_out_quint())
        } else {
            Transition::new(Duration::from_millis(theme_motion::SIDEBAR_OUT_MS))
                .ease(motion::ease_out_cubic)
        };
        let pane_amount = transition(
            "rule-form-pane",
            if split_edit { 1.0_f32 } else { 0.0 },
            pane_policy,
            window,
            cx,
        )
        .clamp(0.0, 1.0);
        if split_edit {
            if self.pane_draft != self.model.editing {
                self.pane_draft = self.model.editing.clone();
            }
        } else if editing || seeded || !wide || pane_amount <= 0.001 {
            self.pane_draft = None;
        }
        let show_split = split_edit || self.pane_draft.is_some();

        // Keep the splitter bounds in step with the window; a release outside any drop target
        // still ends the drag.
        self.form_split.max = form_pane_max(viewport_width);
        if self.form_split.is_dragging() && !cx.has_active_drag() {
            self.form_split.end();
        }
        if !self.form_split.is_dragging() {
            self.form_split.size = clamp_size(
                self.form_split.size,
                self.form_split.min,
                self.form_split.max,
            );
        }

        // The "applies to all devices" badge sits right after the title, like Electron.
        let header_globe = div()
            .id("applies-everywhere")
            .flex()
            .items_center()
            .gap(px(space::XS))
            .px(px(space::SM))
            .py(px(space::XXS))
            .rounded(px(radii::PILL))
            .text_size(px(typography::H3))
            .text_color(Hsla::from(palette.muted))
            .tooltip_text("Applies to all connected devices")
            .child(
                Icon::new(IconName::Globe)
                    .size(px(metrics::ICON_SM))
                    .text_color(Hsla::from(palette.muted)),
            )
            .child("All devices");

        let content: AnyElement = if self.model.seed_loading {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(space::XXXL))
                .text_color(Hsla::from(palette.muted))
                .child("Loading captured request")
                .into_any_element()
        } else if !self.model.is_loaded() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(space::XXXL))
                .text_color(Hsla::from(palette.muted))
                .child("Connecting")
                .into_any_element()
        } else if show_split {
            let this = cx.entity().downgrade();
            let handle = if pane_amount < 1.0 {
                // Same line as the splitter, but nothing to grab while the pane is moving.
                div()
                    .w(px(SplitterAxis::Vertical.default_thickness() * pane_amount))
                    .h_full()
                    .flex_none()
                    .bg(Hsla::from(palette.line))
                    .into_any_element()
            } else {
                Splitter::new("form-splitter", SplitterAxis::Vertical)
                    .dragging(self.form_split.is_dragging())
                    .focus_handle(&self.form_split_focus)
                    .key_context(contexts::SPLITTER_VERTICAL)
                    .on_reset(move |_window, cx| {
                        let _ = this.update(cx, |this, cx| {
                            this.form_split.reset();
                            cx.notify();
                        });
                    })
                    .render(FormSplitDrag, &palette)
                    .into_any_element()
            };
            // The form keeps its full width and is revealed or covered, so it never re-wraps.
            let form_pane = div()
                .relative()
                .w(px(self.form_split.size * pane_amount))
                .h_full()
                .flex_none()
                .overflow_hidden()
                .bg(Hsla::from(palette.panel))
                .child(
                    div()
                        .w(px(self.form_split.size))
                        .h_full()
                        .child(self.render_form(&palette, cx)),
                )
                // A closing pane only shows its last content; it no longer takes clicks.
                .when(!split_edit, |pane| {
                    pane.child(div().absolute().inset_0().occlude())
                });
            div()
                .size_full()
                .flex()
                .child(div().flex_1().min_w_0().h_full().child(self.render_browser(
                    viewport_width - self.form_split.size * pane_amount,
                    &palette,
                    cx,
                )))
                .child(handle)
                .child(form_pane)
                .into_any_element()
        } else if editing {
            self.render_form(&palette, cx)
        } else {
            self.render_browser(viewport_width, &palette, cx)
        };

        let banners = self.render_banners(&palette, cx);
        let share_dialog = self.render_share_picker(&palette, cx);
        let can_drop = !seeded && !editing && self.share_picker.is_none() && self.model.is_loaded();
        let accent = Hsla::from(palette.accent);
        window_drag_root(div().id("rule-editor-window"))
            .key_context(contexts::LIST_SEARCH_HOST)
            .track_focus(&self.focus_handle)
            .relative()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = event.keystroke.key.as_str();
                let mods = event.keystroke.modifiers;
                if mods.platform
                    && !mods.alt
                    && !mods.shift
                    && !mods.control
                    && matches!(key, "s" | "enter")
                    && let Some(draft) = this.model.editing.as_ref()
                {
                    let (can_save, _) = save_button_state(this.model.mode, draft, this.busy);
                    if can_save {
                        cx.stop_propagation();
                        this.save(window, cx);
                    }
                    return;
                }
                if key == "escape"
                    && !mods.modified()
                    && this
                        .share_picker
                        .as_ref()
                        .is_some_and(|p| !p.saving && !p.closing)
                {
                    cx.stop_propagation();
                    this.dismiss_share_picker(window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &actions::FocusListSearch, window, cx| {
                    this.search.update(cx, |input, cx| input.focus(window, cx));
                }),
            )
            // The detail pane is anchored to the right edge: ← widens it, → narrows it.
            .on_action(
                cx.listener(|this, _: &actions::SplitterDecrease, window, cx| {
                    this.nudge_form_split(metrics::SPLITTER_KEY_STEP, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::SplitterIncrease, window, cx| {
                    this.nudge_form_split(-metrics::SPLITTER_KEY_STEP, window, cx)
                }),
            )
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<FormSplitDrag>, window, cx| {
                    this.on_form_split_move(event, window, cx)
                }),
            )
            .on_drop(cx.listener(|this, _: &FormSplitDrag, _window, cx| this.commit_form_split(cx)))
            .when(can_drop, |d| {
                d.drag_over::<ExternalPaths>(move |style, _, _, _| {
                    style.border_2().border_color(accent)
                })
                .on_drop(cx.listener(
                    |this, paths: &ExternalPaths, window, cx| {
                        this.import_paths(paths.paths().to_vec(), window, cx);
                    },
                ))
            })
            .size_full()
            .flex()
            .flex_col()
            .bg(Hsla::from(palette.bg))
            .text_color(Hsla::from(palette.text))
            .text_size(px(typography::BASE))
            .child(window_header_inline(title, header_globe, &palette))
            .children(banners)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .font_weight(FontWeight::NORMAL)
                    .child(content),
            )
            .children(share_dialog)
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{EngineSnapshot, MockBridge};
    use crate::editors::rule_tree::tests::{folder, rule};

    fn bridge_with(rules: Vec<Rule>, folders: Vec<RuleFolder>, revision: u64) -> MockBridge {
        MockBridge::new("/tmp/streamglass-editor-tests").with_snapshot(EngineSnapshot {
            rules: std::sync::Arc::new(rules),
            folders: std::sync::Arc::new(folders),
            rules_revision: revision,
            ..EngineSnapshot::default()
        })
    }

    fn loaded_model(mode: RuleEditorMode, bridge: &MockBridge) -> RuleEditorModel {
        let mut model = RuleEditorModel::new(mode, None);
        model.refresh(bridge).unwrap();
        model
    }

    #[test]
    fn form_footer_shows_only_when_there_is_something_to_save() {
        let bridge = bridge_with(vec![rule("a", None, Some(0.0))], vec![], 1);
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        assert!(model.begin_edit("a"));
        assert!(!form_footer_visible(model.editing.as_ref().unwrap(), false));
        assert!(form_footer_visible(model.editing.as_ref().unwrap(), true));
        model.update_draft(|rule| rule.pattern = "*changed*".into());
        assert!(form_footer_visible(model.editing.as_ref().unwrap(), false));
        model.begin_new(None);
        assert!(form_footer_visible(model.editing.as_ref().unwrap(), false));
    }

    #[test]
    fn add_rule_keeps_its_label_while_the_list_is_wide_enough() {
        assert_eq!(add_rule_label(ADD_RULE_LABEL_MIN), Some("Add rule"));
        assert_eq!(add_rule_label(LIST_PANE_MIN), None);
    }

    #[test]
    fn new_rule_defaults_per_mode() {
        let bp = new_rule(RuleEditorMode::Breakpoints, None);
        assert_eq!(bp.stages, vec!["request", "response"]);
        assert_eq!(bp.breakpoint, Some(true));
        assert_eq!(bp.script, None);
        assert_eq!(
            (bp.pattern.as_str(), bp.method.as_str(), bp.enabled),
            ("*", "*", Some(true))
        );
        let script = new_rule(RuleEditorMode::Scripts, Some("f1".into()));
        assert_eq!(script.stages, vec!["request"]);
        assert_eq!(script.breakpoint, Some(false));
        assert_eq!(script.script.as_deref(), Some(SCRIPT_TEMPLATE));
        assert_eq!(script.folder_id.as_deref(), Some("f1"));
        assert_ne!(new_rule_id(), new_rule_id());
        assert_eq!(new_rule_id().len(), 36);
        assert_eq!(
            SCRIPT_TEMPLATE,
            SCRIPT_SNIPPETS.map(|(_, s)| s).join("\n\n")
        );
    }

    #[test]
    fn seeded_rule_creation_from_capture() {
        let record = CaptureRecord {
            id: "rec1".into(),
            url: "https://api.example.com/v1/items?x=1".into(),
            method: "POST".into(),
            kind: "http".into(),
            ..Default::default()
        };
        let bridge = bridge_with(vec![], vec![], 3);
        bridge.insert_detail(record.clone());
        let mut model = RuleEditorModel::new(RuleEditorMode::Breakpoints, Some("rec1".into()));
        assert!(model.seed_loading);
        assert_eq!(model.title(), "New breakpoint");
        model.refresh(&bridge).unwrap();
        model.seed_from_record(bridge.get_record_detail("rec1".into()).unwrap().as_ref());
        assert!(!model.seed_loading);
        let draft = model.editing.clone().unwrap();
        assert!(draft.is_new() && !draft.is_dirty());
        assert_eq!(draft.rule.pattern, record.url);
        assert_eq!(draft.rule.method, "POST");
        assert_eq!(draft.rule.stages, vec!["request", "response"]);
        // Saving a seeded rule closes the window.
        assert_eq!(
            model.save_draft(&bridge),
            SaveOutcome::Saved { close_window: true }
        );
        assert_eq!(model.rules().len(), 1);
        assert_eq!(model.revision(), 4);

        let tunnel = CaptureRecord {
            kind: "tunnel".into(),
            ..record.clone()
        };
        let mut model = RuleEditorModel::new(RuleEditorMode::Scripts, Some("rec1".into()));
        model.seed_from_record(Some(&tunnel));
        assert!(model.editing.is_none());
        assert_eq!(
            model.error.as_deref(),
            Some("Encrypted connections cannot seed inspection rules.")
        );
        let mut model = RuleEditorModel::new(RuleEditorMode::Scripts, Some("gone".into()));
        model.seed_from_record(None);
        assert!(model.error.is_some());
    }

    #[test]
    fn validation_blocks_empty_pattern_stages_and_long_scripts() {
        let bridge = bridge_with(vec![], vec![], 0);
        let mut model = loaded_model(RuleEditorMode::Scripts, &bridge);
        model.begin_new(None);
        model.update_draft(|r| r.stages.clear());
        assert_eq!(
            model.save_draft(&bridge),
            SaveOutcome::Invalid("Enter a URL wildcard and select at least one stage.".into())
        );
        model.update_draft(|r| {
            r.stages = vec!["request".into()];
            r.script = Some("x".repeat(SCRIPT_LIMIT + 1));
        });
        assert_eq!(
            model.save_draft(&bridge),
            SaveOutcome::Invalid("Script is 100,001 characters; the limit is 100,000.".into())
        );
        assert!(model.editing.is_some(), "invalid drafts stay open");
        assert!(bridge.calls().iter().all(|c| c != "save_rules"));
    }

    #[test]
    fn breakpoint_with_script_shows_editor_and_validates_limit() {
        let mut bp = rule("bp-script", None, Some(1.0));
        bp.breakpoint = Some(true);
        bp.script = Some("async function onRequest(c,u,r){return r;}".into());
        assert!(rule_shows_script(
            RuleEditorMode::Breakpoints,
            &bp,
            Some(&bp)
        ));

        let mut cleared = bp.clone();
        cleared.script = Some(String::new());
        assert!(rule_shows_script(
            RuleEditorMode::Breakpoints,
            &cleared,
            Some(&bp)
        ));
        assert!(!rule_shows_script(
            RuleEditorMode::Breakpoints,
            &cleared,
            None
        ));

        let mut oversized = bp.clone();
        oversized.script = Some("x".repeat(SCRIPT_LIMIT + 1));
        assert_eq!(
            validate_rule_draft(RuleEditorMode::Breakpoints, &oversized),
            Err("Script is 100,001 characters; the limit is 100,000.".into())
        );
    }

    #[test]
    fn revision_conflict_preserves_draft_and_keep_local_overwrites() {
        let bridge = bridge_with(vec![rule("a", None, Some(1.0))], vec![], 1);
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        assert!(model.begin_edit("a"));
        model.update_draft(|r| r.pattern = "*local-edit*".into());
        assert!(model.is_dirty());

        // Someone else saves first (revision 1 → 2).
        let mut other = rule("a", None, Some(1.0));
        other.pattern = "*remote-edit*".into();
        bridge
            .save_rules(RuleKind::Breakpoints, vec![other], 1)
            .unwrap();

        let outcome = model.save_draft(&bridge);
        assert!(matches!(outcome, SaveOutcome::Conflict(_)));
        assert!(model.conflict.is_some());
        let draft = model.editing.clone().expect("draft kept after 409");
        assert_eq!(draft.rule.pattern, "*local-edit*");
        assert_eq!(draft.base_revision, Some(1));

        model.keep_local_after_conflict(&bridge).unwrap();
        assert!(model.conflict.is_none());
        assert_eq!(model.editing.as_ref().unwrap().base_revision, Some(2));
        assert_eq!(
            model.save_draft(&bridge),
            SaveOutcome::Saved {
                close_window: false
            }
        );
        assert_eq!(model.rules()[0].pattern, "*local-edit*");
        assert_eq!(bridge.snapshot().unwrap().rules[0].pattern, "*local-edit*");
    }

    #[test]
    fn revision_conflict_reload_takes_newer_rule() {
        let bridge = bridge_with(vec![rule("a", None, Some(1.0))], vec![], 1);
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        model.begin_edit("a");
        model.update_draft(|r| r.pattern = "*mine*".into());
        let mut other = rule("a", None, Some(1.0));
        other.pattern = "*theirs*".into();
        bridge
            .save_rules(RuleKind::Breakpoints, vec![other], 1)
            .unwrap();
        assert!(matches!(
            model.save_draft(&bridge),
            SaveOutcome::Conflict(_)
        ));
        model.reload_after_conflict(&bridge).unwrap();
        let draft = model.editing.clone().unwrap();
        assert_eq!(draft.rule.pattern, "*theirs*");
        assert_eq!(draft.base_revision, Some(2));
        assert!(!draft.is_dirty());
    }

    #[test]
    fn list_operations_retry_against_latest_revision() {
        let bridge = bridge_with(
            vec![rule("a", None, Some(1.0)), rule("b", None, Some(2.0))],
            vec![],
            5,
        );
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        // The engine moved on without the model noticing.
        bridge
            .save_rules(
                RuleKind::Breakpoints,
                vec![
                    rule("a", None, Some(1.0)),
                    rule("b", None, Some(2.0)),
                    rule("c", None, Some(3.0)),
                ],
                5,
            )
            .unwrap();
        assert!(model.toggle_rule(&bridge, "a", false));
        let rules = model.rules();
        assert_eq!(rules.len(), 3, "the retry used the refreshed list");
        assert_eq!(
            rules.iter().find(|r| r.id == "a").unwrap().enabled,
            Some(false)
        );
    }

    #[test]
    fn keyboard_and_drag_reorder_persist_rule_order() {
        let bridge = bridge_with(
            vec![
                rule("a", None, Some(1.0)),
                rule("b", None, Some(2.0)),
                rule("c", None, Some(3.0)),
            ],
            vec![],
            0,
        );
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        let order = |m: &RuleEditorModel| m.rows().iter().map(|r| r.id.clone()).collect::<Vec<_>>();
        assert!(model.step(&bridge, &TreeRef::rule("a"), 1));
        assert_eq!(order(&model), vec!["b", "a", "c"]);
        assert!(model.step(&bridge, &TreeRef::rule("c"), -1));
        assert_eq!(order(&model), vec!["b", "c", "a"]);
        assert!(!model.step(&bridge, &TreeRef::rule("b"), -1), "top of list");
        assert!(model.place(
            &bridge,
            &TreeRef::rule("a"),
            &TreeRef::rule("b"),
            DropZone::Before
        ));
        assert_eq!(order(&model), vec!["a", "b", "c"]);
        let saved = bridge.snapshot().unwrap().rules;
        assert_eq!(saved.iter().find(|r| r.id == "a").unwrap().order, Some(1.0));
    }

    #[test]
    fn folder_moves_and_duplicates() {
        let mut f1 = folder("f1", None, Some(10.0));
        f1.kind = "breakpoints".into();
        let bridge = bridge_with(vec![rule("a", None, Some(1.0))], vec![f1], 0);
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        assert!(model.move_to(&bridge, &TreeRef::rule("a"), Some("f1")));
        assert_eq!(model.rules()[0].folder_id.as_deref(), Some("f1"));
        let copy = model.duplicate_rule(&bridge, "a").unwrap();
        let copy_rule = model.rules().into_iter().find(|r| r.id == copy).unwrap();
        assert_eq!(copy_rule.folder_id.as_deref(), Some("f1"));
        assert!(model.move_to(&bridge, &TreeRef::rule("a"), None));
        assert_eq!(
            model
                .rules()
                .iter()
                .find(|r| r.id == "a")
                .unwrap()
                .folder_id,
            None
        );
        // Folder placement goes through the folder route.
        assert!(model.save_folder(
            &bridge,
            &FolderForm {
                id: None,
                parent_id: Some("f1".into()),
                name: "  Inner ".into()
            }
        ));
        assert!(bridge.calls().contains(&"rules_create_folder".to_string()));
        let inner = model
            .folders()
            .into_iter()
            .find(|f| f.name == "Inner")
            .unwrap();
        assert_eq!(inner.parent_id.as_deref(), Some("f1"));
        assert!(!model.save_folder(
            &bridge,
            &FolderForm {
                id: None,
                parent_id: None,
                name: "   ".into()
            }
        ));
        assert_eq!(model.error.as_deref(), Some("Enter a folder name."));
    }

    #[test]
    fn kinds_are_separated() {
        let mut script = rule("s", None, None);
        script.breakpoint = Some(false);
        let mut script_folder = folder("sf", None, None);
        script_folder.kind = "scripts".into();
        let bridge = bridge_with(
            vec![rule("b", None, None), script],
            vec![folder("bf", None, None), script_folder],
            0,
        );
        let bp = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        let sc = loaded_model(RuleEditorMode::Scripts, &bridge);
        assert_eq!(
            bp.rules().iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["b"]
        );
        assert_eq!(
            sc.rules().iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s"]
        );
        assert_eq!(bp.folders().len(), 1);
        assert_eq!(sc.folders()[0].id, "sf");
    }

    #[test]
    fn form_pane_keeps_the_list_readable_and_never_drops_below_its_minimum() {
        // 900px window: the list keeps 260px, the form may grow to 640px.
        assert_eq!(form_pane_max(900.0), 640.0);
        assert_eq!(form_pane_max(1400.0), 1140.0);
        // A window too narrow for both: the minimum wins instead of a negative range.
        assert_eq!(form_pane_max(400.0), FORM_PANE_MIN);
        let split = SplitterState::new(
            SplitterAxis::Vertical,
            FORM_PANE_DEFAULT,
            FORM_PANE_MIN,
            form_pane_max(900.0),
        )
        .inverted();
        assert_eq!(split.size, 440.0);
        // Inverted: dragging the handle left widens the form pane; the bounds clamp it.
        let mut split = split;
        split.begin(gpui_kit::Point {
            x: px(460.0),
            y: px(10.0),
        });
        assert_eq!(
            split.update(gpui_kit::Point {
                x: px(360.0),
                y: px(10.0)
            }),
            Some(540.0)
        );
        assert_eq!(
            split.update(gpui_kit::Point {
                x: px(0.0),
                y: px(10.0)
            }),
            Some(640.0)
        );
        assert_eq!(
            split.update(gpui_kit::Point {
                x: px(900.0),
                y: px(10.0)
            }),
            Some(300.0)
        );
        assert_eq!(split.reset(), 440.0);
    }

    #[test]
    fn snippets_and_digit_grouping() {
        assert_eq!(insert_snippet(SCRIPT_TEMPLATE, "onEvent"), None);
        let only_request = SCRIPT_SNIPPETS[0].1;
        let with_event = insert_snippet(only_request, "onEvent").unwrap();
        assert!(with_event.starts_with(only_request) && with_event.ends_with(SCRIPT_SNIPPETS[2].1));
        assert_eq!(
            insert_snippet("", "onResponse").as_deref(),
            Some(SCRIPT_SNIPPETS[1].1)
        );
        assert_eq!(group_digits(100_000), "100,000");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(1_234_567), "1,234,567");
    }

    #[test]
    fn match_preview_handles_empty_invalid_no_captures_tunnels_and_cap_500() {
        use crate::bridge::synthetic_row;

        assert_eq!(
            evaluate_match_preview("   ", "*", &[]),
            MatchPreview::EmptyPattern
        );
        assert!(matches!(
            evaluate_match_preview(&"*".repeat(PATTERN_MAX_CHARS + 1), "*", &[]),
            MatchPreview::InvalidPattern(_)
        ));
        assert_eq!(
            evaluate_match_preview("*example.com*", "*", &[]),
            MatchPreview::NoCaptures
        );

        let mut rows: Vec<Arc<StateRow>> = Vec::new();
        // Encrypted tunnels should never match inspection rules.
        let mut tunnel = synthetic_row("t1", "CONNECT", "https://api.example.com:443", 999.0);
        tunnel.kind = "tunnel".into();
        tunnel.is_encrypted = Some(true);
        rows.push(Arc::new(tunnel));

        for i in 0..8 {
            rows.push(Arc::new(synthetic_row(
                &format!("m{i}"),
                if i % 2 == 0 { "POST" } else { "GET" },
                &format!("https://api.example.com/v1/items/{i}"),
                500.0 - i as f64,
            )));
        }
        // Duplicate URL to verify sample deduplication while counting total matches.
        rows.push(Arc::new(synthetic_row(
            "m-dup",
            "POST",
            "https://api.example.com/v1/items/0",
            490.0,
        )));

        // Pad past MATCH_PREVIEW_CAP with matching rows at the tail (oldest) to verify the 500 cap.
        for i in 0..550 {
            rows.push(Arc::new(synthetic_row(
                &format!("tail{i}"),
                "POST",
                &format!("https://api.example.com/v1/tail/{i}"),
                100.0 - i as f64,
            )));
        }

        let preview = evaluate_match_preview("*api.example.com/v1/*", "post", &rows);
        match preview {
            MatchPreview::Matches {
                matched,
                readable,
                encrypted,
                samples,
            } => {
                assert_eq!(readable, MATCH_PREVIEW_CAP - 1);
                assert_eq!(encrypted, 1);
                // Within the first 500 rows: 1 tunnel (ignored) + 4 POSTs (m0,m2,m4,m6) + 1 dup + 490 tail POSTs = 495.
                assert_eq!(matched, 495);
                assert_eq!(samples.len(), MATCH_PREVIEW_SAMPLES);
                assert_eq!(samples[0].method, "POST");
                assert_eq!(samples[0].url, "https://api.example.com/v1/items/0");
                assert_eq!(samples[4].url, "https://api.example.com/v1/tail/0");
                assert_eq!(
                    format_match_preview_summary(matched, readable, encrypted),
                    "Matches 495 of 499 readable (1 encrypted not checked)"
                );
                assert_eq!(
                    format_match_preview_summary(3, 10, 0),
                    "Matches 3 of 10 recent captures"
                );
            }
            other => panic!("expected Matches, got {other:?}"),
        }
    }

    #[test]
    fn dirty_exit_decision_and_save_button_state() {
        let bridge = bridge_with(vec![rule("a", None, Some(1.0))], vec![], 1);
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        assert_eq!(exit_decision(model.editing.as_ref()), ExitDecision::Proceed);

        // Untouched new rule skips the unsaved prompt, but Save is still enabled when valid.
        model.begin_new(None);
        let draft = model.editing.as_ref().unwrap();
        assert!(!draft.is_dirty());
        assert_eq!(exit_decision(Some(draft)), ExitDecision::Proceed);
        let (enabled, tooltip) = save_button_state(RuleEditorMode::Breakpoints, draft, false);
        assert!(enabled);
        assert_eq!(tooltip, "Save rule (⌘S)");

        // Editing the new rule requires prompting on exit.
        model.update_draft(|r| r.pattern = "*example.com/v2/*".into());
        assert_eq!(exit_decision(model.editing.as_ref()), ExitDecision::Prompt);

        // Invalid new rule disables Save and explains why.
        model.update_draft(|r| r.stages.clear());
        let (enabled, tooltip) = save_button_state(
            RuleEditorMode::Breakpoints,
            model.editing.as_ref().unwrap(),
            false,
        );
        assert!(!enabled);
        assert!(tooltip.contains("stage"), "{tooltip}");

        // Unchanged existing rule skips exit prompt and disables Save.
        model.begin_edit("a");
        let draft = model.editing.as_ref().unwrap();
        assert_eq!(exit_decision(Some(draft)), ExitDecision::Proceed);
        let (enabled, tooltip) = save_button_state(RuleEditorMode::Breakpoints, draft, false);
        assert!(!enabled);
        assert_eq!(tooltip, "No changes to save");

        // Busy disables Save.
        model.update_draft(|r| r.pattern = "*changed*".into());
        assert_eq!(exit_decision(model.editing.as_ref()), ExitDecision::Prompt);
        let (enabled, tooltip) = save_button_state(
            RuleEditorMode::Breakpoints,
            model.editing.as_ref().unwrap(),
            true,
        );
        assert!(!enabled);
        assert_eq!(tooltip, "Saving");

        // Only Saved allows a pending exit to proceed.
        assert!(save_allows_exit(&SaveOutcome::Saved {
            close_window: false
        }));
        assert!(!save_allows_exit(&SaveOutcome::Invalid("bad".into())));
        assert!(!save_allows_exit(&SaveOutcome::Conflict("stale".into())));
        assert!(!save_allows_exit(&SaveOutcome::Failed("io".into())));
    }

    #[test]
    fn delete_and_undo_restore_folder_and_position() {
        let f1 = folder("f1", None, Some(1.0));
        let bridge = bridge_with(
            vec![
                rule("a", None, Some(1.0)),
                rule("b", Some("f1"), Some(2.0)),
                rule("c", None, Some(3.0)),
            ],
            vec![f1.clone()],
            0,
        );
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);
        assert!(model.delete_rule(&bridge, "b"));
        assert_eq!(
            model
                .rules()
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );
        let undo = model.last_deleted.clone().expect("undo snapshot recorded");
        assert_eq!(undo.index, 1);
        assert_eq!(undo.rule.folder_id.as_deref(), Some("f1"));

        // Restore keeps folder, order and list position.
        assert!(model.undo_delete_rule(&bridge));
        let rules = model.rules();
        assert_eq!(
            rules.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert_eq!(rules[1].folder_id.as_deref(), Some("f1"));
        assert_eq!(rules[1].order, Some(2.0));
        assert!(model.last_deleted.is_none());

        // Missing folder falls back to top level; duplicate id is ignored.
        let orphan_restored = restore_deleted_rule(vec![rule("a", None, Some(1.0))], &[], &undo);
        assert_eq!(orphan_restored[1].id, "b");
        assert_eq!(orphan_restored[1].folder_id, None);
        let dedup = restore_deleted_rule(orphan_restored.clone(), &[f1], &undo);
        assert_eq!(dedup.len(), orphan_restored.len());
    }

    #[test]
    fn toggle_rule_stage_uses_revision_concurrency_and_refuses_last_stage() {
        let mut r = rule("a", None, Some(1.0));
        r.stages = vec!["request".into(), "response".into()];
        let bridge = bridge_with(vec![r], vec![], 3);
        let mut model = loaded_model(RuleEditorMode::Breakpoints, &bridge);

        // Concurrent update bumps revision 3 -> 4 (adds rule "b").
        let mut r_remote = rule("a", None, Some(1.0));
        r_remote.stages = vec!["request".into(), "response".into()];
        bridge
            .save_rules(
                RuleKind::Breakpoints,
                vec![r_remote, rule("b", None, Some(2.0))],
                3,
            )
            .unwrap();

        // Toggling "request" off retries against the refreshed revision and preserves "b".
        assert!(model.toggle_rule_stage(&bridge, "a", "request"));
        assert_eq!(model.revision(), 5);
        let rules = model.rules();
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules.iter().find(|r| r.id == "a").unwrap().stages,
            vec!["response"]
        );

        // Turning off the last active stage ("response") is refused without saving.
        assert!(!model.toggle_rule_stage(&bridge, "a", "response"));
        assert_eq!(model.revision(), 5);
        assert_eq!(
            model.error.as_deref(),
            Some("At least one stage must stay active.")
        );
    }
}
