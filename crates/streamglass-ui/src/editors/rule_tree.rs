//! Nested folder + rule tree for the Breakpoint / JavaScript rules window (`F/RuleTable.tsx`,
//! `F/rule-tree.mjs`, `F/list-search.mjs`, `F/rule-order.mjs`, spec §3.D).
//!
//! The first half is pure model logic (row flattening, search, drag / keyboard placement, folder
//! lift-on-delete and enable cascade) and is unit tested. The second half is the [`RuleTree`]
//! GPUI view: 26px zebra rows, twisty + tri-state folder checkbox, stage dots, drag-to-reorder
//! with before / after / inside zones, ⌥↑/⌥↓ / → / ← / ↵ / ↑ / ↓ keys, the row menu and the
//! inline folder form. The view never persists anything itself; it emits [`RuleTreeEvent`]s
//! that the owning window turns into engine writes.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, DismissEvent, DragMoveEvent, ElementId,
    Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, ParentElement as _, Pixels,
    Point, Render, Role, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, anchored, canvas, deferred, div, ease_out_quint, relative,
};
use streamglass_core::{Rule, RuleFolder};

use super::widgets::{
    bordered_input_invalid, is_double_click, isolate, method_color_selected, mono_font, stage_icon,
    stage_of,
};
use crate::components::{TooltipText as _, menu_shadow, motion};
use crate::state::{NavKey, SelectionInput, TableSelection};
use crate::theme::{
    ActiveStreamglassTheme, StreamglassPalette, alpha, metrics, motion as theme_motion, radii,
    space, typography,
};
use crate::workbench::traffic_table::{click_input, context_menu_input};

// ===========================================================================
// Pure model
// ===========================================================================

/// Folders without an `order` sort before rules (`FOLDER_BASE + index`).
const FOLDER_BASE: f64 = -501.0;
/// Recursion guard for malformed (cyclic or over-deep) folder data.
const MAX_WALK_DEPTH: usize = 64;

/// Whether a tree item is a rule or a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeItemKind {
    Rule,
    Folder,
}

/// Identity of a row (`TreeRef` in `rule-tree.mjs`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TreeRef {
    pub kind: TreeItemKind,
    pub id: String,
}

impl TreeRef {
    pub fn rule(id: impl Into<String>) -> Self {
        Self {
            kind: TreeItemKind::Rule,
            id: id.into(),
        }
    }

    pub fn folder(id: impl Into<String>) -> Self {
        Self {
            kind: TreeItemKind::Folder,
            id: id.into(),
        }
    }
}

/// Where a dragged row lands relative to the target row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DropZone {
    Before,
    After,
    Inside,
}

impl DropZone {
    /// `zoneFor`: folders split 28% / 44% / 28% (before / inside / after), rules split in half.
    pub fn for_position(kind: TreeItemKind, fraction: f32) -> Self {
        match kind {
            TreeItemKind::Folder if fraction < 0.28 => Self::Before,
            TreeItemKind::Folder if fraction > 0.72 => Self::After,
            TreeItemKind::Folder => Self::Inside,
            TreeItemKind::Rule if fraction < 0.5 => Self::Before,
            TreeItemKind::Rule => Self::After,
        }
    }
}

/// Tri-state folder checkbox (all rules on / all off / mixed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderCheckState {
    On,
    Off,
    Mixed,
}

/// New parent and sibling order for a moved item.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub parent_id: Option<String>,
    pub order: f64,
}

/// What a row shows.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleRowItem {
    Rule(Rule),
    Folder {
        folder: RuleFolder,
        /// Expanded (always true while searching).
        open: bool,
        /// Number of rules anywhere below this folder.
        count: usize,
        state: FolderCheckState,
    },
}

/// One flattened table row in display order.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleRow {
    pub id: String,
    pub depth: usize,
    pub parent_id: Option<String>,
    pub order: f64,
    pub item: RuleRowItem,
}

impl RuleRow {
    pub fn kind(&self) -> TreeItemKind {
        match self.item {
            RuleRowItem::Rule(_) => TreeItemKind::Rule,
            RuleRowItem::Folder { .. } => TreeItemKind::Folder,
        }
    }

    pub fn tree_ref(&self) -> TreeRef {
        TreeRef {
            kind: self.kind(),
            id: self.id.clone(),
        }
    }

    pub fn is_open_folder(&self) -> bool {
        matches!(self.item, RuleRowItem::Folder { open: true, .. })
    }
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    kind: TreeItemKind,
    /// Index into the rules or folders slice.
    index: usize,
    order: f64,
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

/// `childrenByParent`: siblings (rules and folders together) sorted by `order`; items without
/// one keep their stored position, folders first. Dangling parent ids fall back to the top level.
fn children_by_parent(
    rules: &[Rule],
    folders: &[RuleFolder],
) -> HashMap<Option<String>, Vec<Entry>> {
    let ids: HashSet<&str> = folders.iter().map(|f| f.id.as_str()).collect();
    let parent_key = |parent: Option<&String>| parent.filter(|p| ids.contains(p.as_str())).cloned();
    let mut map: HashMap<Option<String>, Vec<Entry>> = HashMap::new();
    for (index, folder) in folders.iter().enumerate() {
        let order = finite(folder.order).unwrap_or(FOLDER_BASE + index as f64);
        map.entry(parent_key(folder.parent_id.as_ref()))
            .or_default()
            .push(Entry {
                kind: TreeItemKind::Folder,
                index,
                order,
            });
    }
    for (index, rule) in rules.iter().enumerate() {
        let order = finite(rule.order).unwrap_or(index as f64 + 1.0);
        map.entry(parent_key(rule.folder_id.as_ref()))
            .or_default()
            .push(Entry {
                kind: TreeItemKind::Rule,
                index,
                order,
            });
    }
    for list in map.values_mut() {
        list.sort_by(|a, b| {
            a.order
                .partial_cmp(&b.order)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| match (a.kind, b.kind) {
                    (x, y) if x == y => a.index.cmp(&b.index),
                    (TreeItemKind::Folder, _) => std::cmp::Ordering::Less,
                    _ => std::cmp::Ordering::Greater,
                })
        });
    }
    map
}

fn entry_id<'a>(entry: &Entry, rules: &'a [Rule], folders: &'a [RuleFolder]) -> &'a str {
    match entry.kind {
        TreeItemKind::Rule => &rules[entry.index].id,
        TreeItemKind::Folder => &folders[entry.index].id,
    }
}

fn is_entry(entry: &Entry, item: &TreeRef, rules: &[Rule], folders: &[RuleFolder]) -> bool {
    entry.kind == item.kind && entry_id(entry, rules, folders) == item.id
}

#[derive(Default)]
struct WalkTotals {
    count: usize,
    on: usize,
    shown: usize,
}

/// `ruleRows`: rows in display order. A folder row carries the number of rules below it and
/// whether they are all on, all off or mixed. `visible` filters rules (search): matching rules
/// keep their ancestor folders, which are then shown open; folders with no match disappear.
pub fn rule_rows(
    rules: &[Rule],
    folders: &[RuleFolder],
    visible: Option<&dyn Fn(&Rule) -> bool>,
) -> Vec<RuleRow> {
    let map = children_by_parent(rules, folders);
    let mut rows = Vec::new();
    walk(&map, rules, folders, None, 0, visible, &mut rows);
    rows
}

fn walk(
    map: &HashMap<Option<String>, Vec<Entry>>,
    rules: &[Rule],
    folders: &[RuleFolder],
    parent: Option<&String>,
    depth: usize,
    visible: Option<&dyn Fn(&Rule) -> bool>,
    rows: &mut Vec<RuleRow>,
) -> WalkTotals {
    let mut totals = WalkTotals::default();
    if depth > MAX_WALK_DEPTH {
        return totals;
    }
    let Some(children) = map.get(&parent.cloned()) else {
        return totals;
    };
    for entry in children {
        match entry.kind {
            TreeItemKind::Rule => {
                let rule = &rules[entry.index];
                totals.count += 1;
                if rule.is_enabled() {
                    totals.on += 1;
                }
                if visible.is_none_or(|f| f(rule)) {
                    rows.push(RuleRow {
                        id: rule.id.clone(),
                        depth,
                        parent_id: parent.cloned(),
                        order: entry.order,
                        item: RuleRowItem::Rule(rule.clone()),
                    });
                    totals.shown += 1;
                }
            }
            TreeItemKind::Folder => {
                let folder = &folders[entry.index];
                let open = visible.is_some() || folder.expanded != Some(false);
                let at = rows.len();
                rows.push(RuleRow {
                    id: folder.id.clone(),
                    depth,
                    parent_id: parent.cloned(),
                    order: entry.order,
                    item: RuleRowItem::Folder {
                        folder: folder.clone(),
                        open,
                        count: 0,
                        state: FolderCheckState::Off,
                    },
                });
                let inner = walk(
                    map,
                    rules,
                    folders,
                    Some(&folder.id),
                    depth + 1,
                    visible,
                    rows,
                );
                let state = if inner.count == 0 {
                    if folder.enabled == Some(false) {
                        FolderCheckState::Off
                    } else {
                        FolderCheckState::On
                    }
                } else if inner.on == inner.count {
                    FolderCheckState::On
                } else if inner.on == 0 {
                    FolderCheckState::Off
                } else {
                    FolderCheckState::Mixed
                };
                if let RuleRowItem::Folder {
                    count, state: s, ..
                } = &mut rows[at].item
                {
                    *count = inner.count;
                    *s = state;
                }
                totals.count += inner.count;
                totals.on += inner.on;
                if visible.is_some() && inner.shown == 0 {
                    rows.truncate(at);
                } else {
                    totals.shown += if visible.is_some() { inner.shown } else { 1 };
                    if !open {
                        rows.truncate(at + 1);
                    }
                }
            }
        }
    }
    totals
}

/// Folder ids below a folder (not including it).
pub fn folder_descendants(folders: &[RuleFolder], id: &str) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut frontier: HashSet<String> = HashSet::from([id.to_string()]);
    while !frontier.is_empty() {
        let next: HashSet<String> = folders
            .iter()
            .filter(|f| {
                f.parent_id.as_ref().is_some_and(|p| frontier.contains(p))
                    && !found.contains(&f.id)
                    && f.id != id
            })
            .map(|f| f.id.clone())
            .collect();
        found.extend(next.iter().cloned());
        frontier = next;
    }
    found
}

/// "Outer / Inner" names for menus and the rule form.
pub fn folder_path(folders: &[RuleFolder], id: &str) -> String {
    let by_id: HashMap<&str, &RuleFolder> = folders.iter().map(|f| (f.id.as_str(), f)).collect();
    let mut names = Vec::new();
    let mut cursor = by_id.get(id).copied();
    let mut guard = 0;
    while let Some(folder) = cursor {
        if guard >= 16 {
            break;
        }
        names.push(folder.name.as_str());
        cursor = folder
            .parent_id
            .as_deref()
            .and_then(|p| by_id.get(p).copied());
        guard += 1;
    }
    names.reverse();
    names.join(" / ")
}

/// `dropPlacement`: where a dragged rule or folder lands: before or after the target row, or
/// appended inside a target folder. `None` when the drop is not allowed (a folder into itself
/// or its own contents, a rule "inside" a rule, or a no-op onto itself).
pub fn drop_placement(
    rules: &[Rule],
    folders: &[RuleFolder],
    dragged: &TreeRef,
    target: &TreeRef,
    zone: DropZone,
) -> Option<Placement> {
    if dragged == target {
        return None;
    }
    if dragged.kind == TreeItemKind::Folder
        && target.kind == TreeItemKind::Folder
        && folder_descendants(folders, &dragged.id).contains(&target.id)
    {
        return None;
    }
    let map = children_by_parent(rules, folders);
    let ids: HashSet<&str> = folders.iter().map(|f| f.id.as_str()).collect();
    let raw_parent = match target.kind {
        TreeItemKind::Folder => folders
            .iter()
            .find(|f| f.id == target.id)?
            .parent_id
            .clone(),
        TreeItemKind::Rule => rules.iter().find(|r| r.id == target.id)?.folder_id.clone(),
    };
    if zone == DropZone::Inside {
        if target.kind != TreeItemKind::Folder {
            return None;
        }
        let inside: Vec<&Entry> = map
            .get(&Some(target.id.clone()))
            .map(|list| {
                list.iter()
                    .filter(|e| !is_entry(e, dragged, rules, folders))
                    .collect()
            })
            .unwrap_or_default();
        let order = inside.last().map_or(1.0, |e| e.order + 1.0);
        return Some(Placement {
            parent_id: Some(target.id.clone()),
            order,
        });
    }
    let parent_id = raw_parent.filter(|p| ids.contains(p.as_str()));
    if dragged.kind == TreeItemKind::Folder
        && let Some(parent) = &parent_id
        && (parent == &dragged.id || folder_descendants(folders, &dragged.id).contains(parent))
    {
        return None;
    }
    let siblings: Vec<&Entry> = map
        .get(&parent_id)
        .map(|list| {
            list.iter()
                .filter(|e| !is_entry(e, dragged, rules, folders))
                .collect()
        })
        .unwrap_or_default();
    let at = siblings
        .iter()
        .position(|e| is_entry(e, target, rules, folders))?;
    let here = siblings[at].order;
    let other = match zone {
        DropZone::Before => at
            .checked_sub(1)
            .and_then(|i| siblings.get(i))
            .map(|e| e.order),
        _ => siblings.get(at + 1).map(|e| e.order),
    };
    let order = match other {
        Some(other) => (here + other) / 2.0,
        None if zone == DropZone::Before => here - 1.0,
        None => here + 1.0,
    };
    Some(Placement { parent_id, order })
}

/// Keyboard reordering (⌥↑ = -1, ⌥↓ = +1): one step among the item's own siblings
/// (`stepPlacement`). `None` at either end.
pub fn reorder_item(
    rules: &[Rule],
    folders: &[RuleFolder],
    item: &TreeRef,
    direction: i32,
) -> Option<Placement> {
    let map = children_by_parent(rules, folders);
    for siblings in map.values() {
        let Some(at) = siblings
            .iter()
            .position(|e| is_entry(e, item, rules, folders))
        else {
            continue;
        };
        let neighbour = if direction < 0 {
            at.checked_sub(1)
        } else {
            Some(at + 1)
        };
        let neighbour = neighbour.and_then(|i| siblings.get(i))?;
        let target = TreeRef {
            kind: neighbour.kind,
            id: entry_id(neighbour, rules, folders).to_string(),
        };
        let zone = if direction < 0 {
            DropZone::Before
        } else {
            DropZone::After
        };
        return drop_placement(rules, folders, item, &target, zone);
    }
    None
}

/// "Move to ▸": append inside `folder_id`, or after the last top-level item when `None`.
pub fn move_to_folder(
    rules: &[Rule],
    folders: &[RuleFolder],
    item: &TreeRef,
    folder_id: Option<&str>,
) -> Option<Placement> {
    match folder_id {
        Some(folder) => drop_placement(
            rules,
            folders,
            item,
            &TreeRef::folder(folder),
            DropZone::Inside,
        ),
        None => {
            let collapsed: Vec<RuleFolder> = folders
                .iter()
                .map(|f| RuleFolder {
                    expanded: Some(false),
                    ..f.clone()
                })
                .collect();
            let top = rule_rows(rules, &collapsed, None);
            let last = top
                .iter()
                .rev()
                .find(|row| row.tree_ref() != *item)
                .map_or(0.0, |row| row.order);
            Some(Placement {
                parent_id: None,
                order: last + 1.0,
            })
        }
    }
}

/// Apply a placement to the local rule / folder lists (the engine persists the same change).
pub fn apply_placement(
    rules: &mut [Rule],
    folders: &mut [RuleFolder],
    item: &TreeRef,
    placement: &Placement,
) {
    match item.kind {
        TreeItemKind::Rule => {
            if let Some(rule) = rules.iter_mut().find(|r| r.id == item.id) {
                rule.order = Some(placement.order);
                rule.folder_id = placement.parent_id.clone();
            }
        }
        TreeItemKind::Folder => {
            if let Some(folder) = folders.iter_mut().find(|f| f.id == item.id) {
                folder.order = Some(placement.order);
                folder.parent_id = placement.parent_id.clone();
            }
        }
    }
}

/// Deleting a folder lifts its rules and child folders up one level; nothing inside is deleted
/// (mirrors `EngineState::delete_folder`).
pub fn delete_folder_lifting(
    rules: &[Rule],
    folders: &[RuleFolder],
    id: &str,
) -> (Vec<Rule>, Vec<RuleFolder>) {
    let parent = folders
        .iter()
        .find(|f| f.id == id)
        .and_then(|f| f.parent_id.clone());
    let folders = folders
        .iter()
        .filter(|f| f.id != id)
        .map(|f| {
            let mut f = f.clone();
            if f.parent_id.as_deref() == Some(id) {
                f.parent_id = parent.clone();
            }
            f
        })
        .collect();
    let rules = rules
        .iter()
        .map(|r| {
            let mut r = r.clone();
            if r.folder_id.as_deref() == Some(id) {
                r.folder_id = parent.clone();
            }
            r
        })
        .collect();
    (rules, folders)
}

/// Folder enable/disable cascades to every folder and rule below it (mirrors
/// `EngineState::update_folder`).
pub fn cascade_folder_enabled(
    rules: &mut [Rule],
    folders: &mut [RuleFolder],
    id: &str,
    enabled: bool,
) {
    let below = folder_descendants(folders, id);
    for folder in folders.iter_mut() {
        if folder.id == id || below.contains(&folder.id) {
            folder.enabled = Some(enabled);
        }
    }
    for rule in rules.iter_mut() {
        if rule
            .folder_id
            .as_ref()
            .is_some_and(|f| f == id || below.contains(f))
        {
            rule.enabled = Some(enabled);
        }
    }
}

/// `matchesListSearch`: every whitespace-separated term appears (case-insensitive) somewhere.
pub fn matches_list_search(query: &str, values: &[Option<&str>]) -> bool {
    let query = query.trim().to_lowercase();
    let terms: Vec<&str> = query.split_whitespace().collect();
    if terms.is_empty() {
        return true;
    }
    let text = values
        .iter()
        .flatten()
        .copied()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    terms.iter().all(|term| text.contains(term))
}

/// `matchesRuleSearch`: name, URL, method (`*` also matches "any"), stages ("event SSE"),
/// folder name, enabled / disabled and the script source.
pub fn matches_rule_search(rule: &Rule, query: &str, folders: &[RuleFolder]) -> bool {
    let stages: Vec<&str> = rule
        .stages
        .iter()
        .map(|s| {
            if s == "event" {
                "event SSE"
            } else {
                s.as_str()
            }
        })
        .collect();
    let folder = rule
        .folder_id
        .as_deref()
        .and_then(|id| folders.iter().find(|f| f.id == id))
        .map(|f| f.name.as_str());
    let mut values: Vec<Option<&str>> = vec![
        rule_name(rule),
        Some(rule.pattern.as_str()),
        Some(rule.method.as_str()),
        (rule.method == "*").then_some("any"),
    ];
    values.extend(stages.into_iter().map(Some));
    values.push(folder);
    values.push(Some(if rule.is_enabled() {
        "enabled"
    } else {
        "disabled"
    }));
    values.push(rule.script.as_deref());
    matches_list_search(query, &values)
}

/// Rows for the current search: the full tree when the query is blank, otherwise matching
/// rules with their ancestor folders (shown open).
pub fn filter_rule_tree(rules: &[Rule], folders: &[RuleFolder], query: &str) -> Vec<RuleRow> {
    if query.trim().is_empty() {
        return rule_rows(rules, folders, None);
    }
    let visible = |rule: &Rule| matches_rule_search(rule, query, folders);
    rule_rows(rules, folders, Some(&visible))
}

/// The optional `name` a rule keeps in its passthrough keys.
pub fn rule_name(rule: &Rule) -> Option<&str> {
    rule.extra.get("name").and_then(|v| v.as_str())
}

/// Set (or clear, when blank) a rule's `name`.
pub fn set_rule_name(rule: &mut Rule, name: &str) {
    rule.extra
        .insert("name".into(), serde_json::Value::String(name.to_string()));
}

/// Display label of a rule row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleLabel {
    /// The user gave the rule its own name.
    pub custom: bool,
    /// Row text: the custom name, or the last URL segment.
    pub text: String,
    /// Accessible label: the custom name, or `METHOD pattern`.
    pub label: String,
}

/// An untitled rule is named by the last segment of its URL pattern, such as "dateflow" for
/// `*flight/dateflow`.
pub fn pattern_name(pattern: &str) -> String {
    let base = pattern.split(['?', '#']).next().unwrap_or("");
    base.split('/')
        .map(|part| part.replace('*', ""))
        .filter(|part| !part.is_empty())
        .last()
        .unwrap_or_else(|| pattern.to_string())
}

/// `ruleLabel`.
pub fn rule_label(rule: &Rule) -> RuleLabel {
    let method = if rule.method.is_empty() {
        "*"
    } else {
        rule.method.as_str()
    };
    let name = rule_name(rule).map(str::trim).filter(|n| !n.is_empty());
    let custom = name.filter(|n| {
        *n != "Untitled rule"
            && *n != "Untitled script"
            && *n != rule.pattern
            && *n != format!("{method} {}", rule.pattern)
    });
    match custom {
        Some(name) => RuleLabel {
            custom: true,
            text: name.to_string(),
            label: name.to_string(),
        },
        None => RuleLabel {
            custom: false,
            text: pattern_name(&rule.pattern),
            label: format!("{method} {}", rule.pattern),
        },
    }
}

/// `upsertRule`: replace by id, or append.
pub fn upsert_rule(rules: &[Rule], updated: &Rule) -> Vec<Rule> {
    if rules.iter().any(|r| r.id == updated.id) {
        rules
            .iter()
            .map(|r| {
                if r.id == updated.id {
                    updated.clone()
                } else {
                    r.clone()
                }
            })
            .collect()
    } else {
        rules
            .iter()
            .cloned()
            .chain(std::iter::once(updated.clone()))
            .collect()
    }
}

/// A copy of `id` with `new_id`, placed right after the original among its siblings. A custom
/// name gets a " copy" suffix.
pub fn duplicate_rule(
    rules: &[Rule],
    folders: &[RuleFolder],
    id: &str,
    new_id: String,
) -> Option<Rule> {
    let original = rules.iter().find(|r| r.id == id)?;
    let mut copy = original.clone();
    copy.id = new_id;
    let label = rule_label(original);
    if label.custom {
        set_rule_name(&mut copy, &format!("{} copy", label.text));
    }
    let mut with_copy = rules.to_vec();
    with_copy.push(copy.clone());
    let placement = drop_placement(
        &with_copy,
        folders,
        &TreeRef::rule(&copy.id),
        &TreeRef::rule(id),
        DropZone::After,
    )?;
    copy.order = Some(placement.order);
    copy.folder_id = placement.parent_id;
    Some(copy)
}

/// What a key press in the focused tree does (`onRowKey`).
#[derive(Debug, Clone, PartialEq)]
pub enum TreeKeyCommand {
    /// ⌥↑ / ⌥↓ (only while not searching).
    Step { item: TreeRef, direction: i32 },
    /// → / ← on a folder, or ↵ on a folder (toggle).
    Expand { id: String, expanded: bool },
    /// ↵ on a rule.
    Edit(String),
    /// ↑ / ↓ moves keyboard focus.
    Focus(TreeRef),
}

/// Map a key (GPUI key name) on the focused row to a command.
pub fn tree_key_command(
    rows: &[RuleRow],
    focused: Option<&TreeRef>,
    key: &str,
    alt: bool,
    searching: bool,
) -> Option<TreeKeyCommand> {
    let index = focused.and_then(|f| rows.iter().position(|r| r.tree_ref() == *f));
    let Some(index) = index else {
        return match key {
            "down" | "up" if !alt => rows.first().map(|r| TreeKeyCommand::Focus(r.tree_ref())),
            _ => None,
        };
    };
    let row = &rows[index];
    match key {
        "up" | "down" if alt => (!searching).then(|| TreeKeyCommand::Step {
            item: row.tree_ref(),
            direction: if key == "up" { -1 } else { 1 },
        }),
        "right" | "left" if row.kind() == TreeItemKind::Folder => Some(TreeKeyCommand::Expand {
            id: row.id.clone(),
            expanded: key == "right",
        }),
        "enter" => Some(match row.kind() {
            TreeItemKind::Rule => TreeKeyCommand::Edit(row.id.clone()),
            TreeItemKind::Folder => TreeKeyCommand::Expand {
                id: row.id.clone(),
                expanded: !row.is_open_folder(),
            },
        }),
        "up" => index
            .checked_sub(1)
            .map(|i| TreeKeyCommand::Focus(rows[i].tree_ref())),
        "down" => rows
            .get(index + 1)
            .map(|r| TreeKeyCommand::Focus(r.tree_ref())),
        _ => None,
    }
}

// ===========================================================================
// View
// ===========================================================================

/// Rules shown right now, top to bottom (rules in closed folders are not listed).
fn visible_rule_ids(rows: &[RuleRow]) -> Vec<String> {
    rows.iter()
        .filter(|row| row.kind() == TreeItemKind::Rule)
        .map(|row| row.id.clone())
        .collect()
}

/// Label of the Share command for a multi-selection.
#[must_use]
pub fn share_label(count: usize) -> String {
    format!("Share {count} rules")
}

/// Inline folder form: create (`id: None`, optionally inside `parent_id`) or rename.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderForm {
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub name: String,
}

/// Toggle `stage` (`"request"`, `"response"`, or `"event"`) in `stages`. Turning off the last
/// active stage is refused so a rule always keeps at least one stage.
pub fn toggle_stage_list(stages: &[String], stage: &str) -> Result<Vec<String>, &'static str> {
    if !matches!(stage, "request" | "response" | "event") {
        return Err("Invalid rule stage.");
    }
    if stages.iter().any(|s| s == stage) {
        let remaining: Vec<String> = stages
            .iter()
            .filter(|s| s.as_str() != stage)
            .cloned()
            .collect();
        if remaining.is_empty() {
            return Err("At least one stage must stay active.");
        }
        Ok(remaining)
    } else {
        let mut next: Vec<String> = stages.to_vec();
        next.push(stage.to_string());
        next.sort_by_key(|s| match s.as_str() {
            "request" => 0,
            "response" => 1,
            "event" => 2,
            _ => 3,
        });
        next.dedup();
        Ok(next)
    }
}

/// Requests from the tree to its window.
#[derive(Debug, Clone, PartialEq)]
pub enum RuleTreeEvent {
    ToggleRule {
        id: String,
        enabled: bool,
    },
    ToggleRuleStage {
        id: String,
        stage: &'static str,
    },
    ToggleFolder {
        id: String,
        enabled: bool,
    },
    Expand {
        id: String,
        expanded: bool,
    },
    Edit(String),
    DuplicateRule(String),
    /// Share these rules (list order) as one file.
    ShareRules(Vec<String>),
    /// The multi-selection changed; the window shows its size on the Share button.
    SelectionChanged,
    DeleteRule(String),
    DeleteFolder(String),
    /// "Add rule" (top level) or "+" / "Add rule here" on a folder.
    AddRule(Option<String>),
    /// Drag-and-drop.
    Place {
        dragged: TreeRef,
        target: TreeRef,
        zone: DropZone,
    },
    /// "Move to ▸" (`None` = Top level).
    MoveTo {
        item: TreeRef,
        folder: Option<String>,
    },
    /// ⌥↑ / ⌥↓ or Move up / Move down.
    Step {
        item: TreeRef,
        direction: i32,
    },
    /// Inline folder form submitted.
    SaveFolder(FolderForm),
}

/// Drag payload for a row.
#[derive(Debug, Clone)]
pub struct DraggedTreeItem {
    pub item: TreeRef,
    pub label: SharedString,
}

struct DragPreview {
    kind: TreeItemKind,
    label: SharedString,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let glyph = match self.kind {
            TreeItemKind::Folder => IconName::Folder,
            TreeItemKind::Rule => IconName::CirclePause,
        };
        div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .px(px(space::MD))
            .py(px(space::XS))
            .rounded(px(radii::CARD))
            .bg(Hsla::from(palette.raised))
            .border_1()
            .border_color(Hsla::from(palette.accent))
            .shadow(menu_shadow(palette.rule_menu_shadow))
            .text_size(px(typography::BASE))
            .font_weight(FontWeight::MEDIUM)
            .text_color(Hsla::from(palette.text))
            .child(
                Icon::new(glyph)
                    .size(px(metrics::ICON_MD))
                    .text_color(Hsla::from(palette.accent)),
            )
            .child(self.label.clone())
    }
}

struct RowMenu {
    menu: Entity<PopupMenu>,
    row: TreeRef,
    position: Point<Pixels>,
    _subscription: Subscription,
}

/// The rule table view (`RuleTable`).
pub struct RuleTree {
    focus_handle: FocusHandle,
    rows: Vec<RuleRow>,
    folders: Vec<RuleFolder>,
    searching: bool,
    disabled: bool,
    /// True while a background rule/folder write is in flight (disables checkboxes and stage dots
    /// only so selection, editing and navigation stay responsive).
    saving: bool,
    empty_message: SharedString,
    focused: Option<TreeRef>,
    /// Rules picked with ⌘-click, ⇧-click, ⇧↑/⇧↓ or ⌘A. Folders are never part of it.
    selection: TableSelection,
    /// Rule currently open in the owning window's detail pane: highlighted independent of
    /// keyboard focus so the master/detail link stays visible.
    editing_id: Option<String>,
    hovered_row: Option<TreeRef>,
    drop_target: Option<(TreeRef, DropZone)>,
    invalid_drop_target: Option<TreeRef>,
    menu: Option<RowMenu>,
    folder_form: Option<FolderForm>,
    folder_error: Option<&'static str>,
    folder_truncated: bool,
    folder_input: Entity<InputState>,
    /// Painted width of the tree, measured every frame by a prepaint canvas, so the compact
    /// column layout follows the split pane live while it is dragged.
    width: Option<f32>,
    scroll: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RuleTreeEvent> for RuleTree {}

impl Focusable for RuleTree {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// Column widths (`rule-list.css`): name 32%, method 72, each stage 72.
const METHOD_COL: f32 = 72.0;
const STAGE_COL: f32 = 72.0;
/// `@media (max-width: 640px)` in `rule-list.css`: method 54, stage 24 (header text hidden),
/// name 42%.
const COMPACT_WIDTH: f32 = 640.0;
const METHOD_COL_COMPACT: f32 = 54.0;
const STAGE_COL_COMPACT: f32 = 24.0;
const FOLDER_NAME_MAX_CHARS: usize = 128;
const NAME_FRACTION: f32 = 0.32;
const NAME_FRACTION_COMPACT: f32 = 0.42;
/// Narrowest stage column that still fits its text label ("Response"); below it the header shows
/// the stage icon, so a label is never cut off while the columns animate.
const STAGE_LABEL_MIN: f32 = 60.0;
const INDENT_BASE: f32 = 8.0;
const INDENT_STEP: f32 = 18.0;
const STAGE_COLUMNS: [(&str, &str); 3] = [
    ("request", "Request"),
    ("response", "Response"),
    ("event", "SSE"),
];

/// Column metrics for the tree's current width (compact below [`COMPACT_WIDTH`]).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Cols {
    name_fraction: f32,
    method: f32,
    stage: f32,
}

impl Cols {
    /// Metrics between the compact (`0.0`) and the wide (`1.0`) layout.
    fn at(progress: f32) -> Self {
        let t = progress.clamp(0.0, 1.0);
        let mix = |from: f32, to: f32| from + (to - from) * t;
        Self {
            name_fraction: mix(NAME_FRACTION_COMPACT, NAME_FRACTION),
            method: mix(METHOD_COL_COMPACT, METHOD_COL),
            stage: mix(STAGE_COL_COMPACT, STAGE_COL),
        }
    }

    fn shows_stage_labels(&self) -> bool {
        self.stage >= STAGE_LABEL_MIN
    }
}

fn is_compact(width: Option<f32>) -> bool {
    width.is_some_and(|w| w < COMPACT_WIDTH)
}

impl RuleTree {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let folder_input = cx.new(|cx| InputState::new(window, cx).placeholder("Folder name"));
        let subscription = cx.subscribe_in(
            &folder_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let name = input.read(cx).value().to_string();
                    let char_count = name.chars().count();
                    this.folder_truncated = char_count > FOLDER_NAME_MAX_CHARS;
                    if this.folder_error.is_some() && !name.trim().is_empty() {
                        this.folder_error = None;
                    }
                    if let Some(form) = this.folder_form.as_mut() {
                        form.name = name.chars().take(FOLDER_NAME_MAX_CHARS).collect();
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.submit_folder_form(cx),
                _ => {}
            },
        );
        Self {
            focus_handle: cx.focus_handle(),
            rows: Vec::new(),
            folders: Vec::new(),
            searching: false,
            disabled: false,
            saving: false,
            empty_message: SharedString::default(),
            focused: None,
            selection: TableSelection::default(),
            editing_id: None,
            hovered_row: None,
            drop_target: None,
            invalid_drop_target: None,
            menu: None,
            folder_form: None,
            folder_error: None,
            folder_truncated: false,
            folder_input,
            width: None,
            scroll: ScrollHandle::new(),
            _subscriptions: vec![subscription],
        }
    }

    /// Replace the displayed rows (already filtered / flattened by the window).
    pub fn set_data(
        &mut self,
        rows: Vec<RuleRow>,
        folders: Vec<RuleFolder>,
        searching: bool,
        empty_message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        if let Some(menu) = &self.menu
            && !rows.iter().any(|r| r.tree_ref() == menu.row)
        {
            self.menu = None;
        }
        // Only rules on screen stay selected, so Share never includes a rule the user cannot see.
        let visible: HashSet<String> = visible_rule_ids(&rows).into_iter().collect();
        self.selection.prune(&visible);
        self.rows = rows;
        self.folders = folders;
        self.searching = searching;
        self.empty_message = empty_message.into();
        cx.notify();
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    /// Disable only checkboxes and stage toggle dots while a rule/folder write is saving.
    pub fn set_saving(&mut self, saving: bool, cx: &mut Context<Self>) {
        if self.saving != saving {
            self.saving = saving;
            cx.notify();
        }
    }

    /// Mark the rule open in the detail pane (`None` clears it). The row is highlighted and
    /// scrolled into view.
    pub fn set_editing(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if self.editing_id == id {
            return;
        }
        if let Some(id) = &id
            && let Some(index) = self
                .rows
                .iter()
                .position(|r| r.kind() == TreeItemKind::Rule && &r.id == id)
        {
            let top_form = self
                .folder_form
                .as_ref()
                .is_some_and(|f| f.id.is_none() && f.parent_id.is_none());
            self.scroll.scroll_to_item(index + usize::from(top_form));
            // The open rule is where the next ⌘-click or ⇧-click starts from.
            if self.selection.bulk_count() == 0 {
                self.selection.apply(&[], SelectionInput::Only(id.clone()));
            }
        }
        self.editing_id = id;
        cx.notify();
    }

    /// Column metrics for this frame. Crossing the compact breakpoint glides between the two
    /// layouts; the first measured layout is adopted without animating.
    fn animated_cols(&self, window: &mut Window, cx: &mut Context<Self>) -> Cols {
        let id = if self.width.is_some() {
            "rule-tree-cols"
        } else {
            "rule-tree-cols-unmeasured"
        };
        let target = if is_compact(self.width) { 0.0 } else { 1.0 };
        Cols::at(transition(
            id,
            target,
            Transition::new(Duration::from_millis(theme_motion::FAST_MS)).ease(ease_out_quint()),
            window,
            cx,
        ))
    }

    pub fn rows(&self) -> &[RuleRow] {
        &self.rows
    }

    pub fn folder_form(&self) -> Option<&FolderForm> {
        self.folder_form.as_ref()
    }

    /// Show the inline folder form (create at top level / inside a folder, or rename).
    pub fn open_folder_form(
        &mut self,
        form: FolderForm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = form.name.clone();
        self.folder_form = Some(form);
        self.folder_error = None;
        self.folder_truncated = false;
        self.menu = None;
        self.folder_input.update(cx, |input, cx| {
            input.set_value(name, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub fn close_folder_form(&mut self, cx: &mut Context<Self>) {
        self.folder_form = None;
        self.folder_error = None;
        self.folder_truncated = false;
        cx.notify();
    }

    /// Rules in the multi-selection, in list order; empty unless two or more are selected.
    #[must_use]
    pub fn selected_rules(&self) -> Vec<String> {
        if self.selection.bulk_count() == 0 {
            return Vec::new();
        }
        self.selection.targets(&visible_rule_ids(&self.rows))
    }

    /// Apply a selection change and tell the window when the multi-selection is affected.
    fn select(&mut self, input: SelectionInput, cx: &mut Context<Self>) {
        let was_bulk = self.selection.bulk_count();
        let ordered = visible_rule_ids(&self.rows);
        if self.selection.apply(&ordered, input) {
            if was_bulk > 0 || self.selection.bulk_count() > 0 {
                cx.emit(RuleTreeEvent::SelectionChanged);
            }
            cx.notify();
        }
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): click a rule with modifiers.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_select(&mut self, input: SelectionInput, cx: &mut Context<Self>) {
        self.select(input, cx);
    }

    /// ⌘A, Esc and ⇧↑/⇧↓. Returns whether the key was used.
    fn on_selection_key(&mut self, keystroke: &Keystroke, cx: &mut Context<Self>) -> bool {
        let mods = keystroke.modifiers;
        let input = match keystroke.key.as_str() {
            "a" if mods.platform && !mods.shift && !mods.alt && !mods.control => {
                SelectionInput::SelectAll
            }
            "escape" if !mods.modified() && self.selection.bulk_count() > 0 => {
                SelectionInput::ClearMulti
            }
            "up" | "down" if mods.shift && !mods.alt && !mods.platform && !mods.control => {
                SelectionInput::Key {
                    key: if keystroke.key == "up" {
                        NavKey::Up
                    } else {
                        NavKey::Down
                    },
                    extend: true,
                }
            }
            _ => return false,
        };
        self.select(input, cx);
        if let Some(id) = &self.selection.focused_id {
            self.focused = Some(TreeRef::rule(id));
        }
        true
    }

    /// Keyboard focus on a row (and on the tree).
    pub fn focus_row(&mut self, item: TreeRef, window: &mut Window, cx: &mut Context<Self>) {
        self.focused = Some(item);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn sortable(&self) -> bool {
        !self.searching && !self.disabled
    }

    fn submit_folder_form(&mut self, cx: &mut Context<Self>) {
        let Some(form) = self.folder_form.clone() else {
            return;
        };
        if form.name.trim().is_empty() {
            self.folder_error = Some("Enter a folder name.");
            cx.notify();
            return;
        }
        self.folder_error = None;
        cx.emit(RuleTreeEvent::SaveFolder(form));
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) || self.disabled {
            return;
        }
        let keystroke = &event.keystroke;
        if self.on_selection_key(keystroke, cx) {
            cx.stop_propagation();
            cx.notify();
            return;
        }
        let Some(command) = tree_key_command(
            &self.rows,
            self.focused.as_ref(),
            &keystroke.key,
            keystroke.modifiers.alt,
            self.searching,
        ) else {
            return;
        };
        cx.stop_propagation();
        match command {
            TreeKeyCommand::Step { item, direction } => {
                cx.emit(RuleTreeEvent::Step { item, direction })
            }
            TreeKeyCommand::Expand { id, expanded } => {
                cx.emit(RuleTreeEvent::Expand { id, expanded })
            }
            TreeKeyCommand::Edit(id) => {
                self.select(SelectionInput::Only(id.clone()), cx);
                cx.emit(RuleTreeEvent::Edit(id));
            }
            TreeKeyCommand::Focus(item) => {
                self.select(
                    match item.kind {
                        TreeItemKind::Rule => SelectionInput::Only(item.id.clone()),
                        TreeItemKind::Folder => SelectionInput::ClearMulti,
                    },
                    cx,
                );
                self.focused = Some(item);
            }
        }
        cx.notify();
    }

    fn open_menu(
        &mut self,
        row: &RuleRow,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let item = row.tree_ref();
        let menu_row = item.clone();
        if row.kind() == TreeItemKind::Rule
            && let Some(input) = context_menu_input(&self.selection, &row.id)
        {
            self.select(input, cx);
        }
        self.focused = Some(item.clone());
        // Right-clicking inside a multi-selection offers what applies to all of it.
        let selected = match row.kind() {
            TreeItemKind::Rule => self.selected_rules(),
            TreeItemKind::Folder => Vec::new(),
        };
        let parent_id = row.parent_id.clone();
        let row_kind = row.kind();
        let row_id = row.id.clone();
        let row_item = row.item.clone();
        let folders = self.folders.clone();
        let sortable = self.sortable();
        let tree_weak = cx.entity().downgrade();

        let menu = PopupMenu::build(window, cx, move |mut menu, window, cx| {
            menu = menu.min_w(px(200.0));
            if !selected.is_empty() {
                let share = tree_weak.clone();
                let clear = tree_weak;
                return menu
                    .item(
                        PopupMenuItem::new(share_label(selected.len()))
                            .icon(IconName::Share2)
                            .on_click(move |_, _, cx| {
                                let _ = share.update(cx, |_, cx| {
                                    cx.emit(RuleTreeEvent::ShareRules(selected.clone()));
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new("Clear selection").on_click(move |_, _, cx| {
                            let _ = clear.update(cx, |tree, cx| {
                                tree.select(SelectionInput::ClearMulti, cx);
                            });
                        }),
                    );
            }
            match &row_item {
                RuleRowItem::Folder { folder, open, .. } => {
                    let id = folder.id.clone();
                    let open = *open;
                    let name = folder.name.clone();
                    menu = menu
                        .item(
                            PopupMenuItem::new("Add rule here")
                                .icon(IconName::Plus)
                                .on_click({
                                    let tree = tree_weak.clone();
                                    let id = id.clone();
                                    move |_, _, cx| {
                                        let _ = tree.update(cx, |_, cx| {
                                            cx.emit(RuleTreeEvent::AddRule(Some(id.clone())));
                                        });
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new("New folder inside")
                                .icon(IconName::FolderPlus)
                                .on_click({
                                    let tree = tree_weak.clone();
                                    let id = id.clone();
                                    move |_, window, cx| {
                                        let _ = tree.update(cx, |this, cx| {
                                            if !open {
                                                cx.emit(RuleTreeEvent::Expand {
                                                    id: id.clone(),
                                                    expanded: true,
                                                });
                                            }
                                            this.open_folder_form(
                                                FolderForm {
                                                    id: None,
                                                    parent_id: Some(id.clone()),
                                                    name: String::new(),
                                                },
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Rename")
                                .icon(IconName::Pencil)
                                .on_click({
                                    let tree = tree_weak.clone();
                                    move |_, window, cx| {
                                        let _ = tree.update(cx, |this, cx| {
                                            this.open_folder_form(
                                                FolderForm {
                                                    id: Some(id.clone()),
                                                    parent_id: None,
                                                    name: name.clone(),
                                                },
                                                window,
                                                cx,
                                            );
                                        });
                                    }
                                }),
                        );
                }
                RuleRowItem::Rule(rule) => {
                    let id = rule.id.clone();
                    menu = menu
                        .item(PopupMenuItem::new("Edit").icon(IconName::Pencil).on_click({
                            let tree = tree_weak.clone();
                            let id = id.clone();
                            move |_, _, cx| {
                                let _ = tree.update(cx, |_, cx| {
                                    cx.emit(RuleTreeEvent::Edit(id.clone()));
                                });
                            }
                        }))
                        .item(
                            PopupMenuItem::new("Duplicate")
                                .icon(IconName::Copy)
                                .on_click({
                                    let tree = tree_weak.clone();
                                    let id = id.clone();
                                    move |_, _, cx| {
                                        let _ = tree.update(cx, |_, cx| {
                                            cx.emit(RuleTreeEvent::DuplicateRule(id.clone()));
                                        });
                                    }
                                }),
                        )
                        .item(
                            PopupMenuItem::new("Share")
                                .icon(IconName::Share2)
                                .on_click({
                                    let tree = tree_weak.clone();
                                    move |_, _, cx| {
                                        let _ = tree.update(cx, |_, cx| {
                                            cx.emit(RuleTreeEvent::ShareRules(vec![id.clone()]));
                                        });
                                    }
                                }),
                        );
                }
            }

            let excluded =
                (item.kind == TreeItemKind::Folder).then(|| folder_descendants(&folders, &item.id));
            let move_folders = folders.clone();
            let move_item = item.clone();
            let move_parent = parent_id.clone();
            let move_tree = tree_weak.clone();
            menu = menu.separator().submenu_with_icon(
                Some(Icon::new(IconName::FolderInput)),
                "Move to",
                window,
                cx,
                move |mut sub, _, _| {
                    let top_item = move_item.clone();
                    let top_tree = move_tree.clone();
                    sub = sub.item(
                        PopupMenuItem::new("Top level")
                            .checked(move_parent.is_none())
                            .on_click(move |_, _, cx| {
                                let _ = top_tree.update(cx, |_, cx| {
                                    cx.emit(RuleTreeEvent::MoveTo {
                                        item: top_item.clone(),
                                        folder: None,
                                    });
                                });
                            }),
                    );
                    for folder in &move_folders {
                        if move_item.kind == TreeItemKind::Folder
                            && (folder.id == move_item.id
                                || excluded
                                    .as_ref()
                                    .is_some_and(|desc| desc.contains(&folder.id)))
                        {
                            continue;
                        }
                        let path = folder_path(&move_folders, &folder.id);
                        let folder_id = folder.id.clone();
                        let target_item = move_item.clone();
                        let tree = move_tree.clone();
                        sub = sub.item(
                            PopupMenuItem::new(path)
                                .checked(move_parent.as_deref() == Some(folder.id.as_str()))
                                .on_click(move |_, _, cx| {
                                    let _ = tree.update(cx, |_, cx| {
                                        cx.emit(RuleTreeEvent::MoveTo {
                                            item: target_item.clone(),
                                            folder: Some(folder_id.clone()),
                                        });
                                    });
                                }),
                        );
                    }
                    sub
                },
            );

            if sortable {
                for (label, direction) in [("Move up  ⌥↑", -1), ("Move down  ⌥↓", 1)] {
                    let step_item = item.clone();
                    let tree = tree_weak.clone();
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                        let _ = tree.update(cx, |_, cx| {
                            cx.emit(RuleTreeEvent::Step {
                                item: step_item.clone(),
                                direction,
                            });
                        });
                    }));
                }
            }

            let (delete_label, delete_event) = match row_kind {
                TreeItemKind::Folder => {
                    ("Delete folder", RuleTreeEvent::DeleteFolder(row_id.clone()))
                }
                TreeItemKind::Rule => ("Delete rule", RuleTreeEvent::DeleteRule(row_id.clone())),
            };
            menu.separator().item(
                PopupMenuItem::new(delete_label)
                    .icon(IconName::Trash)
                    .danger()
                    .on_click(move |_, _, cx| {
                        let _ = tree_weak.update(cx, |_, cx| {
                            cx.emit(delete_event.clone());
                        });
                    }),
            )
        });

        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                this.menu = None;
                window.focus(&this.focus_handle, cx);
                cx.notify();
            });
        menu.focus_handle(cx).focus(window, cx);
        self.menu = Some(RowMenu {
            menu,
            row: menu_row,
            position,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn render_header(&self, cols: Cols, palette: &StreamglassPalette) -> impl IntoElement {
        // Header cells never wrap (`.rule-table th{white-space:nowrap;overflow:hidden;text-overflow:ellipsis}`);
        // the compact layout switches the stage labels to compact stage icons with tooltips.
        let cell = |(key, label): (&'static str, &'static str)| {
            let kind = stage_of(key);
            div()
                .id(SharedString::from(format!("rule-head-{key}")))
                .w(px(cols.stage))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .tooltip_text(label)
                .when(cols.shows_stage_labels(), |d| d.child(label))
                .when(!cols.shows_stage_labels(), |d| {
                    d.child(
                        Icon::new(stage_icon(kind))
                            .size(px(metrics::ICON_SM))
                            .text_color(Hsla::from(palette.stage_color(kind))),
                    )
                })
        };
        div()
            .h(px(metrics::COLUMN_HEADING_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(Hsla::from(palette.line))
            .bg(Hsla::from(palette.panel))
            .text_size(px(typography::COLUMN_HEADING))
            .text_color(Hsla::from(palette.text_secondary))
            .font_weight(FontWeight::MEDIUM)
            .child(
                div()
                    .w(relative(cols.name_fraction))
                    .flex_none()
                    .min_w_0()
                    .pl(px(INDENT_BASE))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child("Name"),
            )
            .child(
                div()
                    .w(px(cols.method))
                    .flex_none()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child("Method"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child("Matching rule"),
            )
            .children(STAGE_COLUMNS.map(cell))
            .pr(px(space::SM))
    }

    fn render_folder_form(
        &self,
        depth: usize,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let form = self.folder_form.clone();
        let can_save = form.as_ref().is_some_and(|f| !f.name.trim().is_empty());
        let label = if form.as_ref().is_some_and(|f| f.id.is_some()) {
            "Save folder"
        } else {
            "Create folder"
        };
        let invalid = self.folder_error.is_some();
        let anim_id = SharedString::from(format!(
            "rule-folder-form-{}-{}",
            form.as_ref().and_then(|f| f.id.as_deref()).unwrap_or("new"),
            form.as_ref()
                .and_then(|f| f.parent_id.as_deref())
                .unwrap_or("top")
        ));
        motion::fade_in(
            div()
                .id("rule-folder-form")
                .h(px(30.0))
                .flex()
                .items_center()
                .gap(px(space::SM))
                .pl(px(INDENT_BASE + depth as f32 * INDENT_STEP))
                .pr(px(space::MD))
                .bg(Hsla::from(palette.raised))
                .border_b_1()
                .border_color(Hsla::from(palette.line))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.close_folder_form(cx);
                    }
                }))
                .child(
                    Icon::new(IconName::Folder)
                        .size(px(metrics::ICON_MD))
                        .text_color(Hsla::from(palette.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(120.0))
                        .max_w(px(260.0))
                        .child(bordered_input_invalid(
                            Input::new(&self.folder_input)
                                .small()
                                .aria_label("Folder name"),
                            invalid,
                            palette,
                        )),
                )
                .when_some(self.folder_error, |d, err| {
                    d.child(
                        div()
                            .flex_none()
                            .text_size(px(typography::CELL_TIME))
                            .text_color(Hsla::from(palette.danger))
                            .child(err),
                    )
                })
                .when(self.folder_truncated, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_size(px(typography::CELL_TIME))
                            .text_color(Hsla::from(palette.q_warn))
                            .child("128 max"),
                    )
                })
                .child(
                    gpui_kit::component::button::Button::new("folder-form-cancel")
                        .label("Cancel")
                        .small()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.close_folder_form(cx)
                        })),
                )
                .child({
                    use gpui_kit::component::button::ButtonVariants as _;
                    gpui_kit::component::button::Button::new("folder-form-save")
                        .label(label)
                        .small()
                        .primary()
                        .disabled(!can_save)
                        .when(can_save, |b| b.cursor_pointer())
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.submit_folder_form(cx)
                        }))
                }),
            anim_id,
            theme_motion::CONTENT_SWAP_MS,
        )
        .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_row(
        &self,
        index: usize,
        row_count: usize,
        row: &RuleRow,
        cols: Cols,
        palette: &StreamglassPalette,
        mono: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let item = row.tree_ref();
        let kind_tag = if row.kind() == TreeItemKind::Folder {
            "f"
        } else {
            "r"
        };
        let row_id = ElementId::from(SharedString::from(format!(
            "rule-row-{kind_tag}-{}",
            row.id
        )));
        let focused = self.focused.as_ref() == Some(&item);
        let editing =
            row.kind() == TreeItemKind::Rule && self.editing_id.as_deref() == Some(row.id.as_str());
        let selecting = self.selection.bulk_count() > 0;
        // With several rules selected only those are highlighted; the open rule keeps its bar.
        let highlighted = if selecting {
            row.kind() == TreeItemKind::Rule && self.selection.selected_ids.contains(&row.id)
        } else {
            focused || editing
        };
        let hovered = self.hovered_row.as_ref() == Some(&item);
        let menu_open = self.menu.as_ref().is_some_and(|m| m.row == item);
        let show_actions = (hovered || (highlighted && !selecting) || menu_open) && !self.disabled;
        let drop = self
            .drop_target
            .as_ref()
            .filter(|(target, _)| *target == item)
            .map(|(_, zone)| *zone);
        let invalid_drop = self.invalid_drop_target.as_ref() == Some(&item);
        let zebra = if index % 2 == 1 {
            palette.row_b
        } else {
            palette.row_a
        };
        let accent: Hsla = palette.accent.into();
        let danger: Hsla = palette.danger.into();
        let muted: Hsla = palette.muted.into();
        let row_enabled = match &row.item {
            RuleRowItem::Rule(rule) => rule.is_enabled(),
            RuleRowItem::Folder { state, .. } => *state != FolderCheckState::Off,
        };
        let row_primary_text: Hsla = if highlighted {
            palette.selection_text.into()
        } else if !row_enabled {
            palette.muted.into()
        } else {
            palette.text.into()
        };
        let row_secondary_text: Hsla = if highlighted {
            palette.selection_muted.into()
        } else {
            palette.muted.into()
        };
        let indent = INDENT_BASE + row.depth as f32 * INDENT_STEP;
        let sortable = self.sortable();
        let disabled = self.disabled;
        let controls_disabled = self.disabled || self.saving;
        let row_bg = Hsla::from(if highlighted {
            if hovered {
                palette.selection_hover
            } else {
                palette.selection
            }
        } else if hovered {
            palette.row_hover
        } else {
            zebra
        });

        let label = match &row.item {
            RuleRowItem::Rule(rule) => rule_label(rule).label,
            RuleRowItem::Folder { folder, .. } => folder.name.clone(),
        };

        let hover_item = item.clone();
        let mut el = div()
            .id(row_id)
            .relative()
            .h(px(metrics::RULE_ROW_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .w_full()
            .pr(px(space::SM))
            .bg(row_bg)
            .text_color(row_primary_text)
            .border_b_1()
            .border_color(Hsla::from(palette.line_subtle))
            .when(!disabled, |s| s.cursor_pointer())
            .when(drop == Some(DropZone::Inside), |s| {
                s.bg(Hsla::from(palette.drop_target_fill()))
            })
            .on_hover(cx.listener(move |this, is_hovered: &bool, _window, cx| {
                if *is_hovered {
                    if this.hovered_row.as_ref() != Some(&hover_item) {
                        this.hovered_row = Some(hover_item.clone());
                        cx.notify();
                    }
                } else if this.hovered_row.as_ref() == Some(&hover_item) {
                    this.hovered_row = None;
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Right, {
                let row = row.clone();
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    if !this.disabled {
                        this.open_menu(&row, event.position, window, cx);
                    }
                })
            });

        el = match &row.item {
            RuleRowItem::Folder { open, .. } => {
                let id = row.id.clone();
                let open = *open;
                el.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    this.focused = Some(TreeRef::folder(&id));
                    window.focus(&this.focus_handle, cx);
                    this.select(SelectionInput::ClearMulti, cx);
                    if is_double_click(event) && !this.disabled {
                        cx.emit(RuleTreeEvent::Expand {
                            id: id.clone(),
                            expanded: !open,
                        });
                    }
                    cx.notify();
                }))
            }
            RuleRowItem::Rule(_) => {
                let id = row.id.clone();
                el.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    let modifiers = event.modifiers();
                    window.focus(&this.focus_handle, cx);
                    this.select(click_input(id.clone(), modifiers), cx);
                    this.focused = this.selection.focused_id.as_deref().map(TreeRef::rule);
                    // ⌘-click and ⇧-click only select; the detail pane keeps its rule.
                    let selects_only = modifiers.platform || modifiers.control || modifiers.shift;
                    if !this.disabled && !selects_only {
                        cx.emit(RuleTreeEvent::Edit(id.clone()));
                    }
                    cx.notify();
                }))
            }
        };

        if sortable {
            let target = item.clone();
            let kind = row.kind();
            let row_parent = row.parent_id.clone();
            el = el
                .on_drag(
                    DraggedTreeItem {
                        item: item.clone(),
                        label: label.clone().into(),
                    },
                    |dragged, _offset, _window, cx| {
                        cx.new(|_| DragPreview {
                            kind: dragged.item.kind,
                            label: dragged.label.clone(),
                        })
                    },
                )
                .on_drag_move::<DraggedTreeItem>({
                    let target = target.clone();
                    cx.listener(
                        move |this, event: &DragMoveEvent<DraggedTreeItem>, _window, cx| {
                            let bounds = event.bounds;
                            if !bounds.contains(&event.event.position) {
                                let mut changed = false;
                                if this.drop_target.as_ref().is_some_and(|(t, _)| *t == target) {
                                    this.drop_target = None;
                                    changed = true;
                                }
                                if this.invalid_drop_target.as_ref() == Some(&target) {
                                    this.invalid_drop_target = None;
                                    changed = true;
                                }
                                if changed {
                                    cx.notify();
                                }
                                return;
                            }
                            let dragged = event.drag(cx).item.clone();
                            let height = f32::from(bounds.size.height).max(1.0);
                            let fraction =
                                f32::from(event.event.position.y - bounds.origin.y) / height;
                            let zone = DropZone::for_position(kind, fraction);
                            let self_drop = dragged == target;
                            let folder_into_desc = dragged.kind == TreeItemKind::Folder && {
                                let desc = folder_descendants(&this.folders, &dragged.id);
                                target.id == dragged.id
                                    || desc.contains(&target.id)
                                    || row_parent
                                        .as_deref()
                                        .is_some_and(|p| p == dragged.id || desc.contains(p))
                            };
                            let invalid = self_drop || folder_into_desc;
                            let next = (!invalid).then_some((target.clone(), zone));
                            let next_invalid =
                                (!self_drop && folder_into_desc).then_some(target.clone());
                            if this.drop_target != next || this.invalid_drop_target != next_invalid
                            {
                                this.drop_target = next;
                                this.invalid_drop_target = next_invalid;
                                cx.notify();
                            }
                        },
                    )
                })
                .on_drop({
                    let target = target.clone();
                    cx.listener(move |this, dragged: &DraggedTreeItem, _window, cx| {
                        this.invalid_drop_target = None;
                        let zone = this
                            .drop_target
                            .take()
                            .filter(|(t, _)| *t == target)
                            .map(|(_, zone)| zone);
                        if let Some(zone) = zone {
                            cx.emit(RuleTreeEvent::Place {
                                dragged: dragged.item.clone(),
                                target: target.clone(),
                                zone,
                            });
                        }
                        cx.notify();
                    })
                });
        }

        let name_cell = div()
            .w(relative(cols.name_fraction))
            .flex_none()
            .min_w_0()
            .pl(px(indent))
            .flex()
            .items_center()
            .gap(px(space::XS))
            .overflow_hidden();

        let name_cell = match &row.item {
            RuleRowItem::Folder {
                folder,
                open,
                count,
                state,
            } => {
                let id = folder.id.clone();
                let open = *open;
                let twisty_id = id.clone();
                let toggle_id = id.clone();
                let state = *state;
                let folder_icon_color = if drop == Some(DropZone::Inside) {
                    accent
                } else if highlighted {
                    Hsla::from(palette.selection_icon)
                } else {
                    row_secondary_text
                };
                name_cell
                    .child(isolate(
                        div()
                            .id(SharedString::from(format!("rule-twisty-{id}")))
                            .role(Role::Button)
                            .aria_label(if open {
                                SharedString::from(format!("Collapse {}", folder.name))
                            } else {
                                SharedString::from(format!("Expand {}", folder.name))
                            })
                            .size(px(metrics::CONTROL_SM))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BADGE))
                            .when(!disabled, |d| {
                                d.cursor_pointer()
                                    .hover(|s| s.bg(Hsla::from(palette.hover)))
                                    .tooltip_text(if open {
                                        "Collapse folder"
                                    } else {
                                        "Expand folder"
                                    })
                            })
                            .child(motion::rotating_chevron(
                                SharedString::from(format!("rule-twisty-icon-{id}")),
                                open,
                                metrics::ICON_SM,
                                if highlighted {
                                    palette.selection_muted
                                } else {
                                    palette.muted
                                },
                                window,
                                cx,
                            ))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                                if !this.disabled {
                                    cx.emit(RuleTreeEvent::Expand {
                                        id: twisty_id.clone(),
                                        expanded: !open,
                                    });
                                }
                            })),
                    ))
                    .child(isolate(
                        Checkbox::new(SharedString::from(format!("rule-folder-check-{id}")))
                            .checked(state == FolderCheckState::On)
                            .indeterminate(state == FolderCheckState::Mixed)
                            .disabled(controls_disabled)
                            .accessibility_label(SharedString::from(format!(
                                "Enable folder {}",
                                folder.name
                            )))
                            .when(state == FolderCheckState::Mixed, |c| {
                                c.tooltip("Some rules in this folder are off")
                            })
                            .small()
                            .when(!controls_disabled, |c| c.cursor_pointer())
                            .on_click(cx.listener(move |this, checked: &bool, _window, cx| {
                                if !this.disabled && !this.saving {
                                    cx.emit(RuleTreeEvent::ToggleFolder {
                                        id: toggle_id.clone(),
                                        enabled: *checked,
                                    });
                                }
                            })),
                    ))
                    .child(
                        Icon::new(if open || drop == Some(DropZone::Inside) {
                            IconName::FolderOpen
                        } else {
                            IconName::Folder
                        })
                        .size(px(metrics::ICON_MD))
                        .text_color(folder_icon_color),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(folder.name.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(space::SM))
                            .h(px(metrics::BADGE_HEIGHT))
                            .flex()
                            .items_center()
                            .rounded(px(radii::PILL))
                            .bg(Hsla::from(if highlighted {
                                palette.selection_hover
                            } else {
                                palette.raised
                            }))
                            .text_size(px(typography::CELL_TIME))
                            .text_color(if highlighted {
                                Hsla::from(palette.selection_text)
                            } else {
                                row_secondary_text
                            })
                            .child(count.to_string()),
                    )
            }
            RuleRowItem::Rule(rule) => {
                let label = rule_label(rule);
                let id = rule.id.clone();
                name_cell
                    .child(div().w(px(metrics::CONTROL_SM)).flex_none())
                    .child(isolate(
                        Checkbox::new(SharedString::from(format!("rule-check-{id}")))
                            .checked(rule.is_enabled())
                            .disabled(controls_disabled)
                            .accessibility_label(SharedString::from(format!(
                                "Enable {}",
                                label.label
                            )))
                            .small()
                            .when(!controls_disabled, |c| c.cursor_pointer())
                            .on_click(cx.listener(move |this, checked: &bool, _window, cx| {
                                if !this.disabled && !this.saving {
                                    cx.emit(RuleTreeEvent::ToggleRule {
                                        id: id.clone(),
                                        enabled: *checked,
                                    });
                                }
                            })),
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .when(!label.custom, |d| d.text_color(row_secondary_text))
                            .when(editing, |d| d.font_weight(FontWeight::SEMIBOLD))
                            .child(label.text),
                    )
            }
        };

        let (method_cell, pattern_cell, stage_cells) = match &row.item {
            RuleRowItem::Rule(rule) => {
                let method = if rule.method.is_empty() || rule.method == "*" {
                    "Any".to_string()
                } else {
                    rule.method.clone()
                };
                let method_color: Hsla = if highlighted {
                    method_color_selected(palette, &rule.method).into()
                } else if !row_enabled {
                    palette.muted.into()
                } else {
                    palette.method_color(&rule.method).into()
                };
                let active_stage_count = STAGE_COLUMNS
                    .iter()
                    .filter(|(k, _)| rule.stages.iter().any(|s| s == k))
                    .count();
                let dot_hover = Hsla::from(if highlighted {
                    palette.selection_hover
                } else {
                    palette.hover
                });
                let stages: Vec<AnyElement> = STAGE_COLUMNS
                    .iter()
                    .map(|(key, stage_name)| {
                        let key: &'static str = key;
                        let on = rule.stages.iter().any(|s| s == key);
                        let is_last_active = on && active_stage_count <= 1;
                        let can_toggle = !controls_disabled && !is_last_active;
                        let rule_id = rule.id.clone();
                        let dot_color = Hsla::from(palette.stage_color(stage_of(key)));
                        let off_border = if highlighted {
                            Hsla::from(palette.selection_muted)
                        } else {
                            Hsla::from(palette.control_border)
                        };
                        let state_suffix = if !row_enabled { " (rule disabled)" } else { "" };
                        let tooltip = if is_last_active {
                            format!(
                                "{stage_name}: active (at least one stage must stay active){state_suffix}"
                            )
                        } else if on {
                            format!("{stage_name}: active (click to turn off){state_suffix}")
                        } else {
                            format!("{stage_name}: off (click to turn on){state_suffix}")
                        };
                        let rule_id_key = rule.id.clone();
                        div()
                            .w(px(cols.stage))
                            .h_full()
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(isolate(
                                div()
                                    .id(SharedString::from(format!("rule-stage-{}-{key}", row.id)))
                                    .role(Role::Button)
                                    .aria_label(SharedString::from(format!(
                                        "{stage_name} stage for {}",
                                        label
                                    )))
                                    .size(px(metrics::CONTROL_SM))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(radii::BADGE))
                                    .when(controls_disabled, |d| d.opacity(alpha::DISABLED))
                                    .when(can_toggle, |d| {
                                        d.cursor_pointer()
                                            .hover(move |s| s.bg(dot_hover))
                                            .active(|s| s.opacity(0.75))
                                    })
                                    .when(!can_toggle, |d| d.cursor_default())
                                    .tooltip_text(tooltip)
                                    .on_click(cx.listener(
                                        move |this, _: &ClickEvent, _window, cx| {
                                            if !this.disabled && !this.saving && !is_last_active {
                                                cx.emit(RuleTreeEvent::ToggleRuleStage {
                                                    id: rule_id.clone(),
                                                    stage: key,
                                                });
                                            }
                                        },
                                    ))
                                    .on_key_down(cx.listener(
                                        move |this, event: &KeyDownEvent, _window, cx| {
                                            if matches!(
                                                event.keystroke.key.as_str(),
                                                "enter" | "space"
                                            ) && !this.disabled
                                                && !this.saving
                                                && !is_last_active
                                            {
                                                cx.stop_propagation();
                                                cx.emit(RuleTreeEvent::ToggleRuleStage {
                                                    id: rule_id_key.clone(),
                                                    stage: key,
                                                });
                                            }
                                        },
                                    ))
                                    .child(
                                        div()
                                            .size(px(7.0))
                                            .rounded(px(radii::PILL))
                                            .when(on, |d| {
                                                d.bg(if row_enabled {
                                                    dot_color
                                                } else {
                                                    dot_color.opacity(0.65)
                                                })
                                            })
                                            .when(!on, |d| d.border_1().border_color(off_border)),
                                    ),
                            ))
                            .into_any_element()
                    })
                    .collect();
                let pattern = rule.pattern.clone();
                (
                    div()
                        .font_family(mono.clone())
                        .text_size(px(typography::CELL_METHOD))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(method_color)
                        .truncate()
                        .child(method)
                        .into_any_element(),
                    div()
                        .id(SharedString::from(format!("rule-pattern-{}", row.id)))
                        .font_family(mono.clone())
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(if highlighted {
                            if row_enabled {
                                Hsla::from(palette.selection_text)
                            } else {
                                Hsla::from(palette.selection_muted)
                            }
                        } else if !row_enabled {
                            muted
                        } else {
                            Hsla::from(palette.text)
                        })
                        .tooltip_text(pattern.clone())
                        .child(pattern)
                        .into_any_element(),
                    stages,
                )
            }
            RuleRowItem::Folder { .. } => (
                div().into_any_element(),
                if invalid_drop {
                    div()
                        .flex()
                        .items_center()
                        .text_size(px(typography::CELL_TIME))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(danger)
                        .child("Can't drop folder into itself")
                        .into_any_element()
                } else if drop == Some(DropZone::Inside) {
                    div()
                        .flex()
                        .items_center()
                        .text_size(px(typography::CELL_TIME))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(accent)
                        .child("Drop inside")
                        .into_any_element()
                } else {
                    div().into_any_element()
                },
                (0..3)
                    .map(|_| div().w(px(cols.stage)).flex_none().into_any_element())
                    .collect(),
            ),
        };

        let action_hover = Hsla::from(if highlighted {
            palette.selection_hover
        } else {
            palette.hover
        });
        let make_more = || {
            let menu_row = row.clone();
            isolate(
                div()
                    .id(SharedString::from(format!(
                        "rule-more-{kind_tag}-{}",
                        row.id
                    )))
                    .role(Role::Button)
                    .aria_label(SharedString::from(format!("More actions for {label}")))
                    .size(px(metrics::CONTROL_SM))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radii::BADGE))
                    .cursor_pointer()
                    .hover(move |s| s.bg(action_hover))
                    .active(|s| s.opacity(0.75))
                    .tooltip_text("More actions")
                    .child(
                        Icon::new(IconName::Ellipsis)
                            .size(px(metrics::ICON_MD))
                            .text_color(if highlighted {
                                Hsla::from(palette.selection_text)
                            } else {
                                row_secondary_text
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            if !this.disabled {
                                this.open_menu(&menu_row, event.position, window, cx);
                            }
                        }),
                    ),
            )
        };
        let (rule_action, folder_actions) = if show_actions {
            match &row.item {
                RuleRowItem::Rule(_) => (Some(make_more()), None),
                RuleRowItem::Folder { folder, .. } => {
                    let id = folder.id.clone();
                    let add = isolate(
                        div()
                            .id(SharedString::from(format!("rule-add-{id}")))
                            .role(Role::Button)
                            .aria_label(SharedString::from(format!("Add rule in {}", folder.name)))
                            .size(px(metrics::CONTROL_SM))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BADGE))
                            .cursor_pointer()
                            .hover(move |s| s.bg(action_hover))
                            .active(|s| s.opacity(0.75))
                            .tooltip_text("Add rule in folder")
                            .child(
                                Icon::new(IconName::Plus)
                                    .size(px(metrics::ICON_MD))
                                    .text_color(if highlighted {
                                        Hsla::from(palette.selection_text)
                                    } else {
                                        row_secondary_text
                                    }),
                            )
                            .on_click(cx.listener(move |_, _: &ClickEvent, _window, cx| {
                                cx.emit(RuleTreeEvent::AddRule(Some(id.clone())));
                            })),
                    );
                    (
                        None,
                        Some(
                            div()
                                .absolute()
                                .right(px(space::SM))
                                .top_0()
                                .bottom_0()
                                .flex()
                                .items_center()
                                .gap(px(space::XXS))
                                .child(add)
                                .child(make_more()),
                        ),
                    )
                }
            }
        } else {
            (None, None)
        };

        let drop_inside_ring = (drop == Some(DropZone::Inside) || invalid_drop).then(|| {
            div()
                .absolute()
                .inset_0()
                .border_2()
                .border_color(if invalid_drop { danger } else { accent })
                .into_any_element()
        });

        let drop_indicator = drop.and_then(|zone| match zone {
            DropZone::Inside => None,
            DropZone::Before | DropZone::After => {
                let dot_top = if zone == DropZone::Before && index == 0 {
                    0.0
                } else if zone == DropZone::After && index + 1 >= row_count {
                    -4.0
                } else {
                    -2.0
                };
                let line = div()
                    .absolute()
                    .left(px(indent))
                    .right(px(space::MD))
                    .h(px(2.0))
                    .bg(accent)
                    .child(
                        div()
                            .absolute()
                            .left(px(-3.0))
                            .top(px(dot_top))
                            .size(px(6.0))
                            .rounded(px(radii::PILL))
                            .bg(accent),
                    );
                Some(match zone {
                    DropZone::Before => line.top(px(0.0)).into_any_element(),
                    DropZone::After => line.bottom(px(0.0)).into_any_element(),
                    DropZone::Inside => unreachable!(),
                })
            }
        });

        let editing_bar = editing.then(|| {
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(2.0))
                .bg(accent)
                .into_any_element()
        });

        el.children(editing_bar)
            .child(name_cell)
            .child(
                div()
                    .w(px(cols.method))
                    .flex_none()
                    .min_w_0()
                    .overflow_hidden()
                    .child(method_cell),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .pr(px(space::XS))
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .overflow_hidden()
                    .child(pattern_cell)
                    .children(rule_action),
            )
            .children(stage_cells)
            .children(folder_actions)
            .children(drop_inside_ring)
            .children(drop_indicator)
            .into_any_element()
    }

    fn render_menu(&self) -> Option<AnyElement> {
        let menu = self.menu.as_ref()?;
        Some(
            deferred(
                anchored()
                    .position(menu.position)
                    .snap_to_window()
                    .child(menu.menu.clone()),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

impl Render for RuleTree {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if (self.drop_target.is_some() || self.invalid_drop_target.is_some())
            && !cx.has_active_drag()
        {
            self.drop_target = None;
            self.invalid_drop_target = None;
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let mono = mono_font(cx);
        let form = self.folder_form.clone();
        let creating_in: Option<Option<String>> = form
            .as_ref()
            .filter(|f| f.id.is_none())
            .map(|f| f.parent_id.clone());
        let renaming: Option<String> = form.as_ref().and_then(|f| f.id.clone());

        let mut body: Vec<AnyElement> = Vec::new();
        if creating_in == Some(None) {
            body.push(self.render_folder_form(0, &palette, cx));
        }
        let rows = self.rows.clone();
        let row_count = rows.len();
        let cols = self.animated_cols(window, cx);
        for (index, row) in rows.iter().enumerate() {
            if row.kind() == TreeItemKind::Folder && renaming.as_deref() == Some(row.id.as_str()) {
                body.push(self.render_folder_form(row.depth, &palette, cx));
            } else {
                body.push(
                    self.render_row(index, row_count, row, cols, &palette, &mono, window, cx),
                );
            }
            if row.kind() == TreeItemKind::Folder
                && creating_in
                    .as_ref()
                    .is_some_and(|p| p.as_deref() == Some(row.id.as_str()))
            {
                body.push(self.render_folder_form(row.depth + 1, &palette, cx));
            }
        }
        let empty = rows.is_empty() && creating_in.is_none();
        let menu = self.render_menu();
        let entity = cx.entity();
        let tree = entity.clone();

        div()
            .id("rule-tree")
            .key_context("RuleTree")
            .track_focus(&self.focus_handle)
            .tab_index(0)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .text_size(px(typography::BASE))
            .text_color(Hsla::from(palette.text))
            .on_key_down(cx.listener(Self::on_key_down))
            .on_drop(cx.listener(|this, _: &DraggedTreeItem, _w, cx| {
                this.drop_target = None;
                this.invalid_drop_target = None;
                cx.notify();
            }))
            // Zero-size-cost width probe: re-lays out the columns only when the compact breakpoint
            // is crossed (live while the split pane is dragged or animates). GPUI ignores a notify
            // sent while it is drawing, so it is deferred; otherwise the old columns would stay
            // until the next mouse or key event.
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let width = zoom::logical(bounds.size.width);
                        entity.update(cx, |this, cx| {
                            let first = this.width.is_none();
                            let was_compact = is_compact(this.width);
                            this.width = Some(width);
                            if first || is_compact(this.width) != was_compact {
                                cx.defer(move |cx| tree.update(cx, |_, cx| cx.notify()));
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(self.render_header(cols, &palette))
            .child(
                div()
                    .id("rule-tree-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .children(body)
                    .when(empty, |d| {
                        d.child(super::widgets::empty_state(
                            IconName::CirclePause,
                            self.empty_message.clone(),
                            None,
                            &palette,
                        ))
                    }),
            )
            .children(menu)
    }
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::Map;

    pub(crate) fn rule(id: &str, folder: Option<&str>, order: Option<f64>) -> Rule {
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

    pub(crate) fn folder(id: &str, parent: Option<&str>, order: Option<f64>) -> RuleFolder {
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

    #[test]
    fn modifier_clicks_select_rules_and_skip_folders() {
        let folders = vec![folder("f", None, Some(1.0))];
        let rules = vec![
            rule("a", None, Some(0.0)),
            rule("b", Some("f"), Some(0.0)),
            rule("c", None, Some(2.0)),
            rule("d", None, Some(3.0)),
        ];
        let ordered = visible_rule_ids(&filter_rule_tree(&rules, &folders, ""));
        assert_eq!(ordered, ["a", "b", "c", "d"]);
        let click = |id: &str, shift: bool, platform: bool| {
            click_input(
                id.into(),
                gpui_kit::Modifiers {
                    shift,
                    platform,
                    ..Default::default()
                },
            )
        };
        let mut selection = TableSelection::default();
        selection.apply(&ordered, click("a", false, false));
        assert_eq!(selection.bulk_count(), 0);
        selection.apply(&ordered, click("c", true, false));
        assert_eq!(selection.targets(&ordered), ["a", "b", "c"]);
        selection.apply(&ordered, click("b", false, true));
        selection.apply(&ordered, click("d", false, true));
        assert_eq!(selection.targets(&ordered), ["a", "c", "d"]);
        assert_eq!(share_label(3), "Share 3 rules");
    }

    fn ids(rows: &[RuleRow]) -> Vec<String> {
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

    #[test]
    fn rows_nest_folders_first_and_count_states() {
        let rules = vec![rule("a", None, None), rule("b", Some("f1"), None), {
            let mut r = rule("c", Some("f2"), None);
            r.enabled = Some(false);
            r
        }];
        let folders = vec![folder("f1", None, None), folder("f2", Some("f1"), None)];
        let rows = rule_rows(&rules, &folders, None);
        assert_eq!(
            ids(&rows),
            vec!["F:f1", "  F:f2", "    R:c", "  R:b", "R:a"]
        );
        match &rows[0].item {
            RuleRowItem::Folder { count, state, .. } => {
                assert_eq!(*count, 2);
                assert_eq!(*state, FolderCheckState::Mixed);
            }
            _ => panic!("folder row expected"),
        }
        match &rows[1].item {
            RuleRowItem::Folder { state, .. } => assert_eq!(*state, FolderCheckState::Off),
            _ => panic!(),
        }
    }

    #[test]
    fn collapsed_folders_hide_children_and_dangling_parents_go_top() {
        let rules = vec![
            rule("a", Some("f1"), None),
            rule("orphan", Some("gone"), None),
        ];
        let mut f1 = folder("f1", None, None);
        f1.expanded = Some(false);
        let rows = rule_rows(&rules, &[f1], None);
        assert_eq!(ids(&rows), vec!["F:f1", "R:orphan"]);
    }

    #[test]
    fn filter_keeps_matching_rules_with_open_ancestors() {
        let mut matching = rule("login", Some("f2"), None);
        set_rule_name(&mut matching, "Login flow");
        let rules = vec![rule("a", None, None), matching, rule("b", Some("f3"), None)];
        let mut f1 = folder("f1", None, None);
        f1.expanded = Some(false);
        let folders = vec![f1, folder("f2", Some("f1"), None), folder("f3", None, None)];
        let rows = filter_rule_tree(&rules, &folders, "login");
        assert_eq!(ids(&rows), vec!["F:f1", "  F:f2", "    R:login"]);
        assert!(rows[0].is_open_folder());
        assert_eq!(
            filter_rule_tree(&rules, &folders, "  ").len(),
            rule_rows(&rules, &folders, None).len()
        );
        // Stage, method-any, folder name and enabled terms.
        assert!(matches_rule_search(&rules[1], "sse", &folders) == false);
        assert!(matches_rule_search(
            &rules[1],
            "any request enabled",
            &folders
        ));
        assert!(matches_rule_search(&rules[1], "F2", &folders));
    }

    #[test]
    fn alt_up_down_reorders_among_siblings() {
        let rules = vec![
            rule("a", None, Some(1.0)),
            rule("b", None, Some(2.0)),
            rule("c", None, Some(3.0)),
        ];
        let folders: Vec<RuleFolder> = vec![];
        // ⌥↓ on a: lands between b and c.
        let down = reorder_item(&rules, &folders, &TreeRef::rule("a"), 1).unwrap();
        assert_eq!(
            down,
            Placement {
                parent_id: None,
                order: 2.5
            }
        );
        // ⌥↑ on c: lands between a and b.
        let up = reorder_item(&rules, &folders, &TreeRef::rule("c"), -1).unwrap();
        assert_eq!(
            up,
            Placement {
                parent_id: None,
                order: 1.5
            }
        );
        // Ends are no-ops.
        assert!(reorder_item(&rules, &folders, &TreeRef::rule("a"), -1).is_none());
        assert!(reorder_item(&rules, &folders, &TreeRef::rule("c"), 1).is_none());
        // Applying the placement reorders the rows.
        let mut moved = rules.clone();
        let mut f = folders.clone();
        apply_placement(&mut moved, &mut f, &TreeRef::rule("a"), &down);
        assert_eq!(ids(&rule_rows(&moved, &f, None)), vec!["R:b", "R:a", "R:c"]);
    }

    #[test]
    fn drag_before_after_inside() {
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
        )
        .unwrap();
        assert_eq!(
            before,
            Placement {
                parent_id: None,
                order: 0.0
            }
        );
        let after = drop_placement(
            &rules,
            &folders,
            &TreeRef::rule("a"),
            &TreeRef::folder("f1"),
            DropZone::After,
        )
        .unwrap();
        assert_eq!(
            after,
            Placement {
                parent_id: None,
                order: 4.0
            }
        );
        let inside = drop_placement(
            &rules,
            &folders,
            &TreeRef::rule("a"),
            &TreeRef::folder("f1"),
            DropZone::Inside,
        )
        .unwrap();
        assert_eq!(
            inside,
            Placement {
                parent_id: Some("f1".into()),
                order: 11.0
            }
        );
        // Rule "inside" a rule, self-drop, folder into its own descendant are refused.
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
            .is_none()
        );
        assert!(
            drop_placement(
                &rules,
                &folders,
                &TreeRef::folder("f1"),
                &TreeRef::rule("x"),
                DropZone::Before
            )
            .is_none()
        );
        // Moving a folder before a sibling works.
        let folder_move = drop_placement(
            &rules,
            &folders,
            &TreeRef::folder("f1"),
            &TreeRef::rule("a"),
            DropZone::Before,
        )
        .unwrap();
        assert_eq!(folder_move.parent_id, None);
        assert!(folder_move.order < 1.0);
    }

    #[test]
    fn move_to_folder_and_top_level() {
        let rules = vec![rule("a", None, Some(1.0)), rule("x", Some("f1"), Some(1.0))];
        let folders = vec![folder("f1", None, Some(2.0))];
        let into = move_to_folder(&rules, &folders, &TreeRef::rule("a"), Some("f1")).unwrap();
        assert_eq!(
            into,
            Placement {
                parent_id: Some("f1".into()),
                order: 2.0
            }
        );
        let top = move_to_folder(&rules, &folders, &TreeRef::rule("x"), None).unwrap();
        assert_eq!(
            top,
            Placement {
                parent_id: None,
                order: 3.0
            }
        );
        let mut r = rules.clone();
        let mut f = folders.clone();
        apply_placement(&mut r, &mut f, &TreeRef::rule("x"), &top);
        assert_eq!(ids(&rule_rows(&r, &f, None)), vec!["R:a", "F:f1", "R:x"]);
    }

    #[test]
    fn delete_folder_lifts_children_one_level() {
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
                .unwrap()
                .parent_id
                .as_deref(),
            Some("outer")
        );
        assert_eq!(rules[0].folder_id.as_deref(), Some("outer"));
        assert_eq!(rules[1].folder_id.as_deref(), Some("outer"));
        // Deleting a top-level folder lifts to the top level.
        let (rules, _) = delete_folder_lifting(&rules, &folders, "outer");
        assert!(rules.iter().all(|r| r.folder_id.is_none()));
    }

    #[test]
    fn folder_enable_cascades_to_descendants() {
        let mut rules = vec![rule("a", Some("f2"), None), rule("b", None, None)];
        let mut folders = vec![folder("f1", None, None), folder("f2", Some("f1"), None)];
        cascade_folder_enabled(&mut rules, &mut folders, "f1", false);
        assert_eq!(rules[0].enabled, Some(false));
        assert_eq!(rules[1].enabled, Some(true));
        assert!(folders.iter().all(|f| f.enabled == Some(false)));
        assert_eq!(
            folder_descendants(&folders, "f1"),
            HashSet::from(["f2".to_string()])
        );
        assert_eq!(folder_path(&folders, "f2"), "F1 / F2");
    }

    #[test]
    fn keyboard_commands_follow_rule_table() {
        let rules = vec![rule("a", Some("f1"), None), rule("b", None, None)];
        let folders = vec![folder("f1", None, None)];
        let rows = rule_rows(&rules, &folders, None);
        let f1 = TreeRef::folder("f1");
        let a = TreeRef::rule("a");
        assert_eq!(
            tree_key_command(&rows, None, "down", false, false),
            Some(TreeKeyCommand::Focus(f1.clone()))
        );
        assert_eq!(
            tree_key_command(&rows, Some(&f1), "down", false, false),
            Some(TreeKeyCommand::Focus(a.clone()))
        );
        assert_eq!(
            tree_key_command(&rows, Some(&a), "up", false, false),
            Some(TreeKeyCommand::Focus(f1.clone()))
        );
        assert_eq!(
            tree_key_command(&rows, Some(&f1), "left", false, false),
            Some(TreeKeyCommand::Expand {
                id: "f1".into(),
                expanded: false
            })
        );
        assert_eq!(
            tree_key_command(&rows, Some(&f1), "right", false, false),
            Some(TreeKeyCommand::Expand {
                id: "f1".into(),
                expanded: true
            })
        );
        assert_eq!(
            tree_key_command(&rows, Some(&f1), "enter", false, false),
            Some(TreeKeyCommand::Expand {
                id: "f1".into(),
                expanded: false
            })
        );
        assert_eq!(
            tree_key_command(&rows, Some(&a), "enter", false, false),
            Some(TreeKeyCommand::Edit("a".into()))
        );
        assert_eq!(
            tree_key_command(&rows, Some(&a), "right", false, false),
            None
        );
        assert_eq!(
            tree_key_command(&rows, Some(&a), "up", true, false),
            Some(TreeKeyCommand::Step {
                item: a.clone(),
                direction: -1
            })
        );
        assert_eq!(
            tree_key_command(&rows, Some(&a), "down", true, true),
            None,
            "sorting is off while searching"
        );
    }

    #[test]
    fn columns_collapse_below_the_640px_breakpoint() {
        assert!(!is_compact(Some(900.0)));
        assert!(!is_compact(None), "unmeasured renders the wide layout");
        assert!(!is_compact(Some(640.0)), "640 itself is still wide");
        assert!(is_compact(Some(575.0)));

        let wide = Cols::at(1.0);
        assert!(wide.shows_stage_labels());
        assert_eq!(
            (wide.method, wide.stage, wide.name_fraction),
            (72.0, 72.0, 0.32)
        );
        let narrow = Cols::at(0.0);
        assert!(!narrow.shows_stage_labels());
        assert_eq!(
            (narrow.method, narrow.stage, narrow.name_fraction),
            (54.0, 24.0, 0.42)
        );
        // Halfway through the glide a label would be cut off, so the icon stays.
        assert!(!Cols::at(0.5).shows_stage_labels());
    }

    #[test]
    fn drop_zone_thresholds() {
        assert_eq!(
            DropZone::for_position(TreeItemKind::Folder, 0.1),
            DropZone::Before
        );
        assert_eq!(
            DropZone::for_position(TreeItemKind::Folder, 0.5),
            DropZone::Inside
        );
        assert_eq!(
            DropZone::for_position(TreeItemKind::Folder, 0.9),
            DropZone::After
        );
        assert_eq!(
            DropZone::for_position(TreeItemKind::Rule, 0.49),
            DropZone::Before
        );
        assert_eq!(
            DropZone::for_position(TreeItemKind::Rule, 0.51),
            DropZone::After
        );
    }

    #[test]
    fn labels_and_duplicates() {
        let mut named = rule("a", None, Some(1.0));
        set_rule_name(&mut named, "Checkout");
        let mut untitled = rule("b", None, Some(2.0));
        untitled.pattern = "*flight/dateflow?x=1".into();
        set_rule_name(&mut untitled, "Untitled rule");
        assert_eq!(
            rule_label(&named),
            RuleLabel {
                custom: true,
                text: "Checkout".into(),
                label: "Checkout".into()
            }
        );
        let label = rule_label(&untitled);
        assert!(!label.custom);
        assert_eq!(label.text, "dateflow");
        assert_eq!(label.label, "* *flight/dateflow?x=1");
        let rules = vec![named.clone(), untitled, rule("c", None, Some(3.0))];
        let copy = duplicate_rule(&rules, &[], "a", "a2".into()).unwrap();
        assert_eq!(copy.id, "a2");
        assert_eq!(rule_name(&copy), Some("Checkout copy"));
        assert_eq!(copy.order, Some(1.5));
        let upserted = upsert_rule(&rules, &copy);
        assert_eq!(upserted.len(), 4);
        let replaced = upsert_rule(
            &upserted,
            &Rule {
                pattern: "*new".into(),
                ..copy.clone()
            },
        );
        assert_eq!(replaced.len(), 4);
        assert_eq!(replaced[3].pattern, "*new");
    }

    #[test]
    fn toggle_stage_list_updates_in_canonical_order_and_refuses_last_stage() {
        let stages = vec!["request".to_string()];
        assert!(toggle_stage_list(&stages, "request").is_err());
        let with_resp = toggle_stage_list(&stages, "response").unwrap();
        assert_eq!(with_resp, vec!["request", "response"]);
        let with_sse = toggle_stage_list(&with_resp, "event").unwrap();
        assert_eq!(with_sse, vec!["request", "response", "event"]);
        let without_req = toggle_stage_list(&with_sse, "request").unwrap();
        assert_eq!(without_req, vec!["response", "event"]);
        let only_sse = toggle_stage_list(&without_req, "response").unwrap();
        assert_eq!(only_sse, vec!["event"]);
        assert!(toggle_stage_list(&only_sse, "event").is_err());
        assert!(toggle_stage_list(&only_sse, "unknown").is_err());
    }
}
