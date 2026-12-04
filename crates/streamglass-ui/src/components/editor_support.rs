//! Shared behavior for every [`Editor`](gpui_kit::component::input::Editor) across Streamglass:
//!
//! 1. **Search auto-scroll**: `gpui-base`'s `set_search_query` updates the match index without
//!    scrolling the editor viewport. [`EditorSearchFollower`] and [`observe_editor_search`] watch
//!    the editor's search session and unfold + scroll the editor's *own* viewport to the active
//!    match whenever the query or match index changes.
//! 2. **Scroll chaining**: `gpui-base` swallows scroll wheel events whenever an editor overflows
//!    vertically, even at its top or bottom edge. [`scroll_chain_overlay`] intercepts vertical
//!    wheel events in the capture phase once the editor is at its top or bottom bound and forwards
//!    them to the enclosing pane's [`ScrollHandle`].
//! 3. **Monaco-style keyboard shortcuts**: [`wrap_editor`] binds `StreamglassCodeEditor` actions
//!    (Find Next/Prev, Replace, Select Next/All Occurrences, Select Line, Delete Line, Move Line
//!    Up/Down, Duplicate Line Up/Down, Toggle Line Comment, Insert Line Above, Fold/Unfold) on
//!    every code editor in the app.

use std::ops::Range;

use gpui_kit::component::input::{EditorState, RopeExt as _};
use gpui_kit::{
    App, Context, DispatchPhase, Div, Entity, Focusable as _, InteractiveElement as _, IntoElement,
    ParentElement as _, ScrollEvent, ScrollHandle, Styled as _, Subscription, Window, canvas, div,
};

use crate::actions;

// ---------------------------------------------------------------------------
// Search auto-scroll
// ---------------------------------------------------------------------------

/// Tracks the last revealed `(query, match_index, match_count)` of an [`EditorState`] so
/// search-driven scrolling runs once per match change without re-entering.
#[derive(Default)]
pub struct EditorSearchFollower {
    last_match: Option<(String, usize, usize)>,
}

impl EditorSearchFollower {
    /// If the editor's active search match changed, unfold and scroll the editor itself to that
    /// match and return its byte range.
    pub fn sync(&mut self, editor: &Entity<EditorState>, cx: &mut App) -> Option<Range<usize>> {
        let (key, range) = {
            let state = editor.read(cx);
            let session = state.search_session();
            let ranges = session.matcher.matched_ranges();
            if !session.open || ranges.is_empty() {
                self.last_match = None;
                return None;
            }
            let ix = session.matcher.current_match_index();
            let key = (session.query.clone(), ix, ranges.len());
            if self.last_match.as_ref() == Some(&key) {
                return None;
            }
            let range = ranges.get(ix)?.clone();
            (key, range)
        };
        self.last_match = Some(key);
        editor.update(cx, |state, cx| {
            scroll_editor_to_range(state, &range, cx);
        });
        Some(range)
    }

    /// Forget the last revealed match (e.g. when the document is replaced).
    pub fn reset(&mut self) {
        self.last_match = None;
    }
}

/// Unfold any fold hiding `range` and scroll the editor's own viewport to reveal it without
/// stealing focus from the Find input.
pub fn scroll_editor_to_range(
    editor: &mut EditorState,
    range: &Range<usize>,
    cx: &mut Context<EditorState>,
) {
    let start = range.start.min(editor.text().len());
    let end = range.end.min(editor.text().len());
    let pos = editor.text().offset_to_position(start);
    editor.unfold_at(pos, cx);
    editor.set_selected_range(start..end, cx);
}

/// Observe `editor` so typing in its Find bar automatically unfolds and scrolls the editor's own
/// content to the active match.
pub fn observe_editor_search<V: 'static>(
    editor: &Entity<EditorState>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Subscription {
    let mut follower = EditorSearchFollower::default();
    cx.observe_in(editor, window, move |_this, editor, _window, cx| {
        let _ = follower.sync(&editor, cx);
    })
}

// ---------------------------------------------------------------------------
// Scroll chaining
// ---------------------------------------------------------------------------

/// Whether a vertical scroll wheel event over an editor should be forwarded to its enclosing
/// scroll container instead of being swallowed by the editor.
///
/// Returns `false` when the editor fits without overflowing (GPUI already bubbles the wheel event
/// to the parent) or when the editor still has room to scroll in the requested direction.
#[must_use]
pub fn should_chain_scroll(
    scroll_y: f64,
    content_height: f64,
    viewport_height: f64,
    delta_y: f32,
) -> bool {
    if viewport_height <= 0.0 || content_height <= viewport_height + 1.0 {
        return false;
    }
    if delta_y.abs() <= f32::EPSILON {
        return false;
    }
    let min_y = (viewport_height - content_height).min(0.0);
    let scrolling_up = delta_y > 0.0;
    let scrolling_down = delta_y < 0.0;
    let at_top = scroll_y >= -0.5;
    let at_bottom = scroll_y <= min_y + 0.5;
    (scrolling_up && at_top) || (scrolling_down && at_bottom)
}

/// Transparent capture-phase listener that chains vertical scroll wheel events at an editor's top
/// or bottom edge into `parent_scroll`.
pub fn scroll_chain_overlay(
    editor: Entity<EditorState>,
    parent_scroll: ScrollHandle,
) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let editor = editor.clone();
            let parent_scroll = parent_scroll.clone();
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                    return;
                }
                let (scroll_y, content_h, viewport_h, line_h) = {
                    let state = editor.read(cx);
                    (
                        state.scroll_y_f64(),
                        state.content_height_f64(),
                        f64::from(f32::from(state.input_bounds().size.height)),
                        state.line_height().unwrap_or_else(|| window.line_height()),
                    )
                };
                let delta = event.delta.pixel_delta(line_h);
                let dx = f32::from(delta.x);
                let dy = f32::from(delta.y);
                if dy.abs() < dx.abs() {
                    return;
                }
                if !should_chain_scroll(scroll_y, content_h, viewport_h, dy) {
                    return;
                }
                let mut offset = parent_scroll.offset();
                let max_y = f32::from(parent_scroll.max_offset().y).max(0.0);
                let next_y = (f32::from(offset.y) + dy).clamp(-max_y, 0.0);
                if (next_y - f32::from(offset.y)).abs() > 0.01 {
                    offset.y = gpui_kit::px(next_y);
                    parent_scroll.set_offset(offset);
                    window.refresh();
                }
                cx.stop_propagation();
            });
        },
    )
    .absolute()
    .size_full()
}

// ---------------------------------------------------------------------------
// Monaco-compatible editor wrapper
// ---------------------------------------------------------------------------

/// Wrap an [`Editor`](gpui_kit::component::input::Editor) element with:
/// - `StreamglassCodeEditor` key context and Monaco-style shortcuts (Find Next/Prev, multi-cursor
///   occurrence selection, line selection/delete/move/duplicate/comment, fold/unfold), and
/// - optional edge scroll chaining into `parent_scroll`.
pub fn wrap_editor(
    editor_state: &Entity<EditorState>,
    editor_el: impl IntoElement,
    parent_scroll: Option<ScrollHandle>,
) -> Div {
    let mut wrapper = div()
        .relative()
        .w_full()
        .key_context(actions::contexts::CODE_EDITOR);

    // Find Next (⌘G / F3) — works from both editor and SearchPanel.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorFindNext, _window, cx| {
            ed.update(cx, |state, cx| {
                let open = state.search_session().open;
                let has_query = !state.search_session().query.is_empty();
                if !open {
                    state.open_search(false, cx);
                    if !has_query {
                        return;
                    }
                }
                if let Some(range) = state.next_search_match(cx) {
                    let pos = state.text().offset_to_position(range.start);
                    state.unfold_at(pos, cx);
                }
            });
        });
    }

    // Find Previous (⇧⌘G / Shift+F3) — works from both editor and SearchPanel.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorFindPrev, _window, cx| {
            ed.update(cx, |state, cx| {
                let open = state.search_session().open;
                let has_query = !state.search_session().query.is_empty();
                if !open {
                    state.open_search(false, cx);
                    if !has_query {
                        return;
                    }
                }
                if let Some(range) = state.previous_search_match(cx) {
                    let pos = state.text().offset_to_position(range.start);
                    state.unfold_at(pos, cx);
                }
            });
        });
    }

    // Select Next Occurrence (⌘D).
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorSelectNextOccurrence, window, cx| {
            if !ed.read(cx).focus_handle(cx).is_focused(window) {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                let current = state.selected_range();
                if current.is_empty() {
                    if let Some(word) = word_range_at(&text, current.start) {
                        state.set_selected_range(word, cx);
                    }
                } else if let Some(next) = next_occurrence_range(&text, &current) {
                    state.add_selection(next, cx);
                }
            });
        });
    }

    // Select All Occurrences (⇧⌘L).
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorSelectAllOccurrences, window, cx| {
            if !ed.read(cx).focus_handle(cx).is_focused(window) {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                let current = state.selected_range();
                let target = if current.is_empty() {
                    match word_range_at(&text, current.start) {
                        Some(word) => word,
                        None => return,
                    }
                } else {
                    current
                };
                let ranges = all_occurrence_ranges(&text, &target);
                if let Some((first, rest)) = ranges.split_first() {
                    state.set_selected_range(first.clone(), cx);
                    for r in rest {
                        state.add_selection(r.clone(), cx);
                    }
                }
            });
        });
    }

    // Select Line (⌘L).
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorSelectLine, window, cx| {
            if !ed.read(cx).focus_handle(cx).is_focused(window) {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                let next = expand_line_selection(&text, state.selected_range());
                state.set_selected_range(next, cx);
            });
        });
    }

    // Delete Line (⇧⌘K) — editable only.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorDeleteLine, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                if let Some((replace_range, replacement, next_sel)) =
                    delete_lines_edit(&text, state.selected_range())
                {
                    apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
                }
            });
        });
    }

    // Move Line Up (⌥↑) — editable only.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorMoveLineUp, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                if let Some((replace_range, replacement, next_sel)) =
                    move_lines_edit(&text, state.selected_range(), true)
                {
                    apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
                }
            });
        });
    }

    // Move Line Down (⌥↓) — editable only.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorMoveLineDown, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                if let Some((replace_range, replacement, next_sel)) =
                    move_lines_edit(&text, state.selected_range(), false)
                {
                    apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
                }
            });
        });
    }

    // Duplicate Line Up (⇧⌥↑) — editable only.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorDuplicateLineUp, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                if let Some((replace_range, replacement, next_sel)) =
                    duplicate_lines_edit(&text, state.selected_range(), true)
                {
                    apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
                }
            });
        });
    }

    // Duplicate Line Down (⇧⌥↓) — editable only.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorDuplicateLineDown, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                if let Some((replace_range, replacement, next_sel)) =
                    duplicate_lines_edit(&text, state.selected_range(), false)
                {
                    apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
                }
            });
        });
    }

    // Toggle Line Comment (⌘/) — editable only; propagates on read-only so ⌘/ opens shortcuts.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorToggleComment, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                if let Some((replace_range, replacement, next_sel)) =
                    toggle_comment_edit(&text, state.selected_range(), "//")
                {
                    apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
                }
            });
        });
    }

    // Insert Line Above (⇧⌘Enter) — editable only.
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorInsertLineAbove, window, cx| {
            let can_edit = {
                let state = ed.read(cx);
                state.is_editable() && state.focus_handle(cx).is_focused(window)
            };
            if !can_edit {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let text = state.text().to_string();
                let (replace_range, replacement, next_sel) =
                    insert_line_above_edit(&text, state.selected_range().start);
                apply_atomic_edit(state, replace_range, replacement, next_sel, window, cx);
            });
        });
    }

    // Fold (⌥⌘[).
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorFold, window, cx| {
            if !ed.read(cx).focus_handle(cx).is_focused(window) {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let row = state.cursor_position().line as usize;
                let target = state
                    .fold_candidates()
                    .iter()
                    .filter(|c| c.start_line <= row && row <= c.end_line)
                    .max_by_key(|c| c.start_line)
                    .map(|c| c.start_line);
                if let Some(start_line) = target {
                    state.set_folded(start_line, true, cx);
                }
            });
        });
    }

    // Unfold (⌥⌘]).
    {
        let ed = editor_state.clone();
        wrapper = wrapper.on_action(move |_: &actions::EditorUnfold, window, cx| {
            if !ed.read(cx).focus_handle(cx).is_focused(window) {
                cx.propagate();
                return;
            }
            ed.update(cx, |state, cx| {
                let pos = state.cursor_position();
                let row = pos.line as usize;
                if !state.set_folded(row, false, cx) {
                    state.unfold_at(pos, cx);
                }
            });
        });
    }

    if let Some(parent_scroll) = parent_scroll {
        wrapper = wrapper.child(scroll_chain_overlay(editor_state.clone(), parent_scroll));
    }

    wrapper.child(editor_el)
}

fn apply_atomic_edit(
    state: &mut EditorState,
    replace_range: Range<usize>,
    replacement: String,
    next_selection: Range<usize>,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    state.set_selected_range(replace_range, cx);
    state.replace(replacement, window, cx);
    state.set_selected_range(next_selection, cx);
}

// ---------------------------------------------------------------------------
// Pure text-editing helpers (unit-tested)
// ---------------------------------------------------------------------------

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte range of the identifier/word touching `offset`.
#[must_use]
pub fn word_range_at(text: &str, offset: usize) -> Option<Range<usize>> {
    if text.is_empty() {
        return None;
    }
    let pos = offset.min(text.len());
    // Ensure we sit on a char boundary.
    let mut anchor = pos;
    while anchor > 0 && !text.is_char_boundary(anchor) {
        anchor -= 1;
    }
    let on_word = text[anchor..].chars().next().is_some_and(is_word_char);
    let before_word = text[..anchor].chars().next_back().is_some_and(is_word_char);
    if !on_word && !before_word {
        return None;
    }
    let mut start = anchor;
    for (i, ch) in text[..anchor].char_indices().rev() {
        if is_word_char(ch) {
            start = i;
        } else {
            break;
        }
    }
    let mut end = anchor;
    for (i, ch) in text[anchor..].char_indices() {
        if is_word_char(ch) {
            end = anchor + i + ch.len_utf8();
        } else {
            break;
        }
    }
    (start < end).then_some(start..end)
}

/// Next occurrence of `text[current]` after `current.end`, wrapping around to the start.
#[must_use]
pub fn next_occurrence_range(text: &str, current: &Range<usize>) -> Option<Range<usize>> {
    if current.start >= current.end || current.end > text.len() {
        return None;
    }
    let needle = &text[current.clone()];
    if needle.is_empty() {
        return None;
    }
    if let Some(rel) = text[current.end..].find(needle) {
        let s = current.end + rel;
        return Some(s..s + needle.len());
    }
    if let Some(rel) = text[..current.start].find(needle) {
        return Some(rel..rel + needle.len());
    }
    None
}

/// Every non-overlapping occurrence of `text[target]` in `text`.
#[must_use]
pub fn all_occurrence_ranges(text: &str, target: &Range<usize>) -> Vec<Range<usize>> {
    if target.start >= target.end || target.end > text.len() {
        return Vec::new();
    }
    let needle = &text[target.clone()];
    if needle.is_empty() {
        return Vec::new();
    }
    text.match_indices(needle)
        .map(|(i, m)| i..i + m.len())
        .collect()
}

/// Start byte offset of the line containing `offset`.
fn line_start(text: &str, offset: usize) -> usize {
    let clamped = offset.min(text.len());
    text[..clamped].rfind('\n').map_or(0, |nl| nl + 1)
}

/// End byte offset (excluding `\n`) of the line containing `offset`.
fn line_end_no_nl(text: &str, offset: usize) -> usize {
    let clamped = offset.min(text.len());
    text[clamped..]
        .find('\n')
        .map_or(text.len(), |rel| clamped + rel)
}

/// Byte span of the full lines covered by `selection` (excluding the trailing `\n` of the last
/// covered line).
fn selected_lines_span(text: &str, selection: Range<usize>) -> Range<usize> {
    let start = line_start(text, selection.start);
    let end_anchor = if selection.end > selection.start
        && selection.end <= text.len()
        && text.as_bytes()[selection.end - 1] == b'\n'
    {
        selection.end - 1
    } else {
        selection.end
    };
    let end = line_end_no_nl(text, end_anchor.max(start));
    start..end
}

/// Monaco `⌘L`: select the current line (including its `\n`), or extend to the next line if the
/// selection already covers complete lines.
#[must_use]
pub fn expand_line_selection(text: &str, selection: Range<usize>) -> Range<usize> {
    let start = line_start(text, selection.start);
    let line_end = line_end_no_nl(text, selection.end);
    let with_nl = (line_end + 1).min(text.len());
    if selection.start == start && selection.end == with_nl && with_nl < text.len() {
        let next_end = line_end_no_nl(text, with_nl);
        start..(next_end + 1).min(text.len())
    } else {
        start..with_nl
    }
}

/// Monaco `⇧⌘K`: delete the line(s) covered by `selection`.
#[must_use]
pub fn delete_lines_edit(
    text: &str,
    selection: Range<usize>,
) -> Option<(Range<usize>, String, Range<usize>)> {
    if text.is_empty() {
        return None;
    }
    let span = selected_lines_span(text, selection);
    let (delete_range, next_cursor) = if span.end < text.len() {
        // Remove the trailing newline too.
        (span.start..span.end + 1, span.start)
    } else if span.start > 0 {
        // Last line: remove the preceding newline.
        (span.start - 1..span.end, span.start - 1)
    } else {
        (0..text.len(), 0)
    };
    Some((delete_range, String::new(), next_cursor..next_cursor))
}

/// Monaco `⌥↑` / `⌥↓`: swap the selected line block with the line above or below.
#[must_use]
pub fn move_lines_edit(
    text: &str,
    selection: Range<usize>,
    up: bool,
) -> Option<(Range<usize>, String, Range<usize>)> {
    let span = selected_lines_span(text, selection.clone());
    if up {
        if span.start == 0 {
            return None;
        }
        let prev_end = span.start - 1;
        let prev_start = line_start(text, prev_end);
        let prev_line = &text[prev_start..prev_end];
        let block = &text[span.clone()];
        let replacement = format!("{block}\n{prev_line}");
        let shift = span.start - prev_start;
        let next_sel = selection.start.saturating_sub(shift)..selection.end.saturating_sub(shift);
        Some((prev_start..span.end, replacement, next_sel))
    } else {
        if span.end >= text.len() {
            return None;
        }
        let next_start = span.end + 1;
        let next_end = line_end_no_nl(text, next_start);
        let next_line = &text[next_start..next_end];
        let block = &text[span.clone()];
        let replacement = format!("{next_line}\n{block}");
        let shift = next_line.len() + 1;
        let next_sel = (selection.start + shift)..(selection.end + shift);
        Some((span.start..next_end, replacement, next_sel))
    }
}

/// Monaco `⇧⌥↑` / `⇧⌥↓`: duplicate the selected line block above or below.
#[must_use]
pub fn duplicate_lines_edit(
    text: &str,
    selection: Range<usize>,
    up: bool,
) -> Option<(Range<usize>, String, Range<usize>)> {
    let span = selected_lines_span(text, selection.clone());
    let block = &text[span.clone()];
    let replacement = format!("{block}\n{block}");
    let next_sel = if up {
        selection
    } else {
        let shift = block.len() + 1;
        (selection.start + shift)..(selection.end + shift)
    };
    Some((span, replacement, next_sel))
}

/// Monaco `⌘/`: toggle `prefix` line comments across the selected line block.
#[must_use]
pub fn toggle_comment_edit(
    text: &str,
    selection: Range<usize>,
    prefix: &str,
) -> Option<(Range<usize>, String, Range<usize>)> {
    let span = selected_lines_span(text, selection);
    let block = &text[span.clone()];
    let lines: Vec<&str> = block.split('\n').collect();
    let non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !l.trim().is_empty())
        .collect();
    let all_commented = !non_empty.is_empty()
        && non_empty
            .iter()
            .all(|l| l.trim_start().starts_with(prefix));

    let updated: Vec<String> = if all_commented {
        lines
            .iter()
            .map(|line| {
                let trimmed = line.trim_start();
                let indent_len = line.len() - trimmed.len();
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    let rest = rest.strip_prefix(' ').unwrap_or(rest);
                    format!("{}{}", &line[..indent_len], rest)
                } else {
                    (*line).to_string()
                }
            })
            .collect()
    } else {
        let min_indent = non_empty
            .iter()
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);
        lines
            .iter()
            .map(|line| {
                if line.trim().is_empty() {
                    (*line).to_string()
                } else {
                    let cut = min_indent.min(line.len());
                    format!("{}{} {}", &line[..cut], prefix, &line[cut..])
                }
            })
            .collect()
    };

    let replacement = updated.join("\n");
    let next_end = span.start + replacement.len();
    Some((span.clone(), replacement, span.start..next_end))
}

/// Monaco `⇧⌘Enter`: insert a blank line with matching indentation above the cursor's line.
#[must_use]
pub fn insert_line_above_edit(text: &str, cursor: usize) -> (Range<usize>, String, Range<usize>) {
    let start = line_start(text, cursor);
    let end = line_end_no_nl(text, start);
    let line = &text[start..end];
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let replacement = format!("{indent}\n");
    let next_cursor = start + indent_len;
    (start..start, replacement, next_cursor..next_cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_chaining_only_triggers_at_overflowing_edges() {
        // Fits without overflowing -> never intercepts (GPUI bubbles natively).
        assert!(!should_chain_scroll(0.0, 200.0, 400.0, -20.0));
        assert!(!should_chain_scroll(0.0, 400.0, 400.0, 20.0));

        // Overflows (viewport 560, content 2000 => min_y = -1440).
        // At top: scrolling up chains, scrolling down stays in editor.
        assert!(should_chain_scroll(0.0, 2000.0, 560.0, 12.0));
        assert!(!should_chain_scroll(0.0, 2000.0, 560.0, -12.0));

        // In the middle: neither direction chains.
        assert!(!should_chain_scroll(-500.0, 2000.0, 560.0, 12.0));
        assert!(!should_chain_scroll(-500.0, 2000.0, 560.0, -12.0));

        // At bottom: scrolling down chains, scrolling up stays in editor.
        assert!(should_chain_scroll(-1440.0, 2000.0, 560.0, -12.0));
        assert!(!should_chain_scroll(-1440.0, 2000.0, 560.0, 12.0));
    }

    #[test]
    fn word_and_occurrence_helpers_find_and_wrap() {
        let text = "foo bar foo baz foo";
        let word = word_range_at(text, 1).unwrap();
        assert_eq!(&text[word.clone()], "foo");
        let second = next_occurrence_range(text, &word).unwrap();
        assert_eq!(second, 8..11);
        let third = next_occurrence_range(text, &second).unwrap();
        assert_eq!(third, 16..19);
        let wrapped = next_occurrence_range(text, &third).unwrap();
        assert_eq!(wrapped, 0..3);
        assert_eq!(
            all_occurrence_ranges(text, &word),
            vec![0..3, 8..11, 16..19]
        );
    }

    #[test]
    fn line_selection_move_duplicate_delete_and_comment() {
        let text = "alpha\nbeta\ngamma";
        // Select line then extend
        let sel1 = expand_line_selection(text, 2..2);
        assert_eq!(sel1, 0..6);
        let sel2 = expand_line_selection(text, sel1);
        assert_eq!(sel2, 0..11);

        // Move second line up
        let (r, rep, next) = move_lines_edit(text, 7..7, true).unwrap();
        assert_eq!(r, 0..10);
        assert_eq!(rep, "beta\nalpha");
        assert_eq!(next, 1..1);

        // Move second line down
        let (r, rep, next) = move_lines_edit(text, 7..7, false).unwrap();
        assert_eq!(r, 6..16);
        assert_eq!(rep, "gamma\nbeta");
        assert_eq!(next, 13..13);

        // Duplicate second line down
        let (r, rep, next) = duplicate_lines_edit(text, 7..7, false).unwrap();
        assert_eq!(r, 6..10);
        assert_eq!(rep, "beta\nbeta");
        assert_eq!(next, 12..12);

        // Delete middle line
        let (r, rep, next) = delete_lines_edit(text, 7..7).unwrap();
        assert_eq!(r, 6..11);
        assert_eq!(rep, "");
        assert_eq!(next, 6..6);

        // Toggle comments on and off
        let (r, commented, _) = toggle_comment_edit("  a\n  b", 0..7, "//").unwrap();
        assert_eq!(r, 0..7);
        assert_eq!(commented, "  // a\n  // b");
        let (_, uncommented, _) = toggle_comment_edit(&commented, 0..commented.len(), "//").unwrap();
        assert_eq!(uncommented, "  a\n  b");

        // Insert line above preserves indentation
        let (r, rep, next) = insert_line_above_edit("  hello\n", 5);
        assert_eq!(r, 0..0);
        assert_eq!(rep, "  \n");
        assert_eq!(next, 2..2);
    }
}
