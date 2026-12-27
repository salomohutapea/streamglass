//! Read-only body viewer (port of `JsonViewer.tsx`): a gpui-component `Editor` over an
//! `EditorState` that is always rendered `.readonly(true)`, with line numbers, folding, the
//! editor's own Find (⌘F while focused), soft wrap, a Copy button and auto height up to 560px.
//!
//! The inspector never edits bodies: the editor rejects input, and nothing here writes back.
//! A refetch of the same text keeps the reader's scroll position. Bodies of 256 KiB or more
//! are formatted on the background executor ([`json_format::prepare_cached`]) so the UI
//! thread never stalls; folding turns off above 2 MiB.

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::input::FoldPlaceholderRenderer;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Editor, EditorState, GutterStyle, WrappingIndent};
use gpui_kit::component::{Icon, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, App, AppContext as _, Bounds, ClipboardItem, Context, Entity, EventEmitter,
    Focusable as _, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels,
    Render, RenderOnce, ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, WeakEntity, Window, div, point, pulsating_between, size,
};

use super::json_format::{self, PreparedJson};
use super::ui;
use crate::actions::FocusSearch;
use crate::components::editor_support::{self, EditorSearchFollower};
use crate::components::motion;
use crate::theme::{
    ActiveStreamglassTheme, metrics, motion as theme_motion, radii, space, typography,
};

/// Vertical padding inside the editor (8px top and bottom).
const EDITOR_PADDING: f32 = 16.0;
/// Smallest editor height (`Math.max(contentHeight, 36)`).
const MIN_EDITOR_HEIGHT: f32 = 36.0;
/// Monotonic counter so every `CodeViewer` instance gets distinct GPUI element IDs.
static NEXT_VIEWER_ID: AtomicU64 = AtomicU64::new(1);

/// Auto height for `lines` lines: `min(560, max(content, 36))`.
#[must_use]
pub fn editor_height(lines: usize) -> f32 {
    (lines as f32 * typography::CODE_LINE_HEIGHT + EDITOR_PADDING)
        .clamp(MIN_EDITOR_HEIGHT, metrics::CODE_VIEW_MAX_HEIGHT)
}

/// Events a [`CodeViewer`] reports to the pane that scrolls it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CodeViewerEvent {
    /// The find bar's current match moved; window-coordinate bounds of the match. The editor
    /// scrolls itself, but a short body is laid out at full height inside the inspector's own
    /// scroll area, so that area must scroll for the match to be seen.
    RevealMatch(Bounds<Pixels>),
}

impl EventEmitter<CodeViewerEvent> for CodeViewer {}

/// Inline clickable pill rendered right after a folded line's opening brace/tag.
/// Reads the active theme dynamically so Dark/Light switches update existing folds.
#[derive(IntoElement)]
struct FoldPlaceholder {
    line: usize,
    editor: WeakEntity<EditorState>,
}

impl RenderOnce for FoldPlaceholder {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let hidden = self.editor.upgrade().and_then(|ed| {
            ed.read(cx)
                .display_map()
                .folded_ranges()
                .iter()
                .find(|r| r.start_line == self.line)
                .map(|r| r.end_line.saturating_sub(r.start_line).saturating_sub(1))
        });
        let label = match hidden {
            Some(1) => "… 1 line".to_string(),
            Some(n) if n > 1 => format!("… {n} lines"),
            _ => "…".to_string(),
        };
        div()
            .ml(px(space::XS))
            .px(px(space::SM))
            .h(px(15.0)) // optical fit inside 20px code line height
            .flex()
            .items_center()
            .rounded(px(radii::BADGE))
            .border_1()
            .border_color(palette.accent.mix(palette.line, 40.0).to_hsla())
            .bg(palette.accent.mix(palette.bg, 12.0).to_hsla())
            .hover(|s| {
                s.bg(palette.accent.mix(palette.bg, 22.0).to_hsla())
                    .border_color(palette.accent.mix(palette.line, 65.0).to_hsla())
            })
            .text_size(px(10.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.accent.to_hsla())
            .child(SharedString::from(label))
    }
}

/// One read-only code pane.
pub struct CodeViewer {
    box_id: SharedString,
    wrap_id: SharedString,
    fold_id: SharedString,
    find_id: SharedString,
    copy_id: SharedString,
    actions_id: SharedString,
    formatting_dot_id: SharedString,
    editor: Entity<EditorState>,
    text: SharedString,
    language: &'static str,
    lines: usize,
    aria_label: SharedString,
    formatting: bool,
    show_copy: bool,
    fill_pane: bool,
    soft_wrap: bool,
    hovered: bool,
    copied: bool,
    parent_scroll: Option<ScrollHandle>,
    search_follower: EditorSearchFollower,
    _format_task: Option<Task<()>>,
    _copy_reset: Option<Task<()>>,
    _editor_observer: Option<Subscription>,
}

impl CodeViewer {
    /// Creates a read-only code viewer with unique element IDs.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let seq = NEXT_VIEWER_ID.fetch_add(1, Ordering::Relaxed);
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("plaintext")
                .line_number(true)
                .soft_wrap(true)
                .wrapping_indent(WrappingIndent::Same)
                .folding(true)
                .searchable(true)
                .active_line_only_when_focused(true)
                .scroll_bounce(false)
                .scroll_beyond_last_line(Some(0))
                .context_menu(true)
        });
        let palette = ActiveStreamglassTheme::palette(cx);
        let weak_editor = editor.downgrade();
        let placeholder: FoldPlaceholderRenderer = Rc::new(move |line| {
            FoldPlaceholder {
                line,
                editor: weak_editor.clone(),
            }
            .into_any_element()
        });
        editor.update(cx, |state, cx| {
            state.set_fold_background(Some(palette.accent.opacity(0.08).to_hsla()), cx);
            state.set_fold_placeholder_renderer(Some(placeholder), cx);
        });
        let observer = cx.observe_in(&editor, window, |this: &mut Self, editor, window, cx| {
            this.follow_search(&editor, window, cx);
        });
        Self {
            box_id: format!("code-viewer-box-{seq}").into(),
            wrap_id: format!("wrap-body-{seq}").into(),
            fold_id: format!("fold-body-{seq}").into(),
            find_id: format!("find-body-{seq}").into(),
            copy_id: format!("copy-body-{seq}").into(),
            actions_id: format!("code-viewer-actions-{seq}").into(),
            formatting_dot_id: format!("code-viewer-fmt-dot-{seq}").into(),
            editor,
            text: SharedString::default(),
            language: "plaintext",
            lines: 1,
            aria_label: "Body text".into(),
            formatting: false,
            show_copy: true,
            fill_pane: false,
            soft_wrap: true,
            hovered: false,
            copied: false,
            parent_scroll: None,
            search_follower: EditorSearchFollower::default(),
            _format_task: None,
            _copy_reset: None,
            _editor_observer: Some(observer),
        }
    }

    /// Attach the enclosing pane's scroll handle so scrolling past the top or bottom of this
    /// viewer chains into the surrounding pane.
    pub fn set_parent_scroll(&mut self, scroll: ScrollHandle) {
        self.parent_scroll = Some(scroll);
    }

    /// Render the editor flush inside a framed pane (fills available height without an inner
    /// rounded border, matching Proxyman's full-bleed Body / Raw panes).
    pub fn set_fill_pane(&mut self, fill: bool) {
        self.fill_pane = fill;
    }

    /// When the find bar's current match changes, scroll the editor itself to the match first,
    /// then report its (clamped) window bounds on the next frame so the surrounding pane can bring
    /// the editor/match into view if needed.
    fn follow_search(
        &mut self,
        editor: &Entity<EditorState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(range) = self.search_follower.sync(editor, cx) {
            cx.on_next_frame(window, move |this, _, cx| this.reveal_match(range, cx));
        }
    }

    fn reveal_match(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let input = editor.input_bounds();
        let bounds = editor.range_to_bounds(&range).or_else(|| {
            // The match is not yet laid out: estimate its row, clamped inside the editor's own
            // viewport so the surrounding pane never scrolls past the editor box.
            let prefix = &self.text.as_bytes()[..range.start.min(self.text.len())];
            let line = prefix.iter().filter(|&&b| b == b'\n').count();
            let line_height = editor.line_height()?;
            let min_y = f32::from(input.origin.y);
            let max_y = (min_y + f32::from(input.size.height) - f32::from(line_height)).max(min_y);
            let raw_y = min_y + EDITOR_PADDING / 2.0 + f32::from(line_height) * line as f32
                - f32::from(editor.scroll_offset().y).abs();
            let y = gpui_kit::px(raw_y.clamp(min_y, max_y));
            Some(Bounds::new(
                point(input.origin.x, y),
                size(input.size.width, line_height),
            ))
        });
        if let Some(bounds) = bounds {
            cx.emit(CodeViewerEvent::RevealMatch(bounds));
        }
    }

    /// Hide the Copy button (e.g. when a parent already offers one).
    pub fn set_show_copy(&mut self, show: bool) {
        self.show_copy = show;
    }

    /// The text currently shown.
    #[must_use]
    pub fn text(&self) -> &SharedString {
        &self.text
    }

    /// Clear any displayed body and cancel any in-flight background formatting task.
    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._format_task = None;
        self._copy_reset = None;
        self.formatting = false;
        self.copied = false;
        if self.text.is_empty() && self.language == "plaintext" {
            cx.notify();
            return;
        }
        self.lines = 1;
        self.language = "plaintext";
        self.aria_label = "Body text".into();
        self.text = SharedString::default();
        self.search_follower.reset();
        self.editor.update(cx, |editor, cx| {
            editor.set_highlighter("plaintext", cx);
            editor.set_folding(true, window, cx);
            editor.set_value("", window, cx);
        });
        cx.notify();
    }

    /// Show a body: `None` is "No body", `unavailable` is the not-retained placeholder (unless a
    /// preview is available via [`Self::show_body_with_preview`]).
    /// Large bodies are formatted off the UI thread; the previous text stays until ready.
    pub fn show_body(
        &mut self,
        text: Option<&str>,
        unavailable: bool,
        content_type: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_body_with_preview(text, None, unavailable, content_type, window, cx);
    }

    /// Show a body with an optional bounded `preview` (used for spilled bodies before lazy-load
    /// and for unavailable bodies that still carry a 64 KiB preview).
    pub fn show_body_with_preview(
        &mut self,
        text: Option<&str>,
        preview: Option<&str>,
        unavailable: bool,
        content_type: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preview = preview.filter(|p| !p.is_empty());
        if unavailable || text.is_none() || (text == Some("") && preview.is_some()) {
            self._format_task = None;
            self.formatting = false;
            let document =
                json_format::viewer_document_with_preview(text, preview, unavailable, false);
            self.apply(document, content_type, window, cx);
            return;
        }
        let text = text.unwrap_or_default();
        if text.len() > json_format::PLAIN_TEXT_LIMIT_BYTES {
            self._format_task = None;
            self.formatting = false;
            let document = PreparedJson {
                text: text.to_string(),
                is_json: false,
            };
            self.apply(document, None, window, cx);
            return;
        }
        if !json_format::needs_background_format(text) {
            self._format_task = None;
            self.formatting = false;
            let prepared = json_format::prepare_cached(text);
            self.apply((*prepared).clone(), content_type, window, cx);
            return;
        }
        self.formatting = true;
        cx.notify();
        let source: Arc<str> = Arc::from(text);
        let content_type = content_type.map(str::to_string);
        let background = cx.background_executor().clone();
        self._format_task = Some(cx.spawn_in(window, async move |this, cx| {
            let prepared = background
                .spawn(async move { json_format::prepare_cached(&source) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.formatting = false;
                this.apply((*prepared).clone(), content_type.as_deref(), window, cx);
            });
        }));
    }

    /// Show an already prepared document.
    pub fn show_document(
        &mut self,
        document: PreparedJson,
        content_type: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._format_task = None;
        self.formatting = false;
        self.apply(document, content_type, window, cx);
    }

    fn apply(
        &mut self,
        document: PreparedJson,
        content_type: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let huge_plain = document.text.len() > json_format::PLAIN_TEXT_LIMIT_BYTES;
        let language = if huge_plain {
            "plaintext"
        } else {
            json_format::language_for(content_type, document.is_json)
        };
        self.aria_label = if document.is_json && !huge_plain {
            "JSON body text".into()
        } else {
            "Body text".into()
        };
        // A refetch of the same body must not reset the reader's scroll position.
        if self.text.as_ref() == document.text && self.language == language {
            cx.notify();
            return;
        }
        let folding = document.text.len() <= json_format::FOLDING_LIMIT_BYTES;
        self.lines = document.text.lines().count().max(1);
        self.language = language;
        self.text = document.text.into();
        self.copied = false;
        self._copy_reset = None;
        self.search_follower.reset();
        let text = self.text.clone();
        self.editor.update(cx, |editor, cx| {
            editor.set_highlighter(language, cx);
            editor.set_folding(folding, window, cx);
            editor.set_value(text, window, cx);
        });
        cx.notify();
    }

    /// Focus the read-only editor and open its find bar.
    pub fn open_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.focus(window, cx);
            editor.open_search(false, cx);
        });
    }

    fn toggle_wrap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.soft_wrap = !self.soft_wrap;
        let wrap = self.soft_wrap;
        self.editor.update(cx, |editor, cx| {
            editor.set_soft_wrap(wrap, window, cx);
        });
        cx.notify();
    }

    fn toggle_fold(&mut self, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            if !editor.display_map().folded_ranges().is_empty() {
                editor.unfold_all(cx);
            } else {
                // Keep the root container open so top-level keys stay scannable; fall back to
                // folding everything when the document has only a single nesting level.
                editor.fold_at_level(2, cx);
                if editor.display_map().folded_ranges().is_empty() {
                    editor.fold_all(cx);
                }
            }
        });
        cx.notify();
    }

    fn copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.text.to_string()));
        self.copied = true;
        cx.notify();
        self._copy_reset = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1400))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.copied = false;
                this._copy_reset = None;
                cx.notify();
            });
        }));
    }
}

impl Render for CodeViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let fill = self.fill_pane;
        let height = editor_height(self.lines);
        let (search_open, has_fold_candidates, has_folded_ranges, editor_focused) = {
            let state = self.editor.read(cx);
            (
                state.search_session().open,
                !state.fold_candidates().is_empty(),
                !state.display_map().folded_ranges().is_empty(),
                state.focus_handle(cx).is_focused(window),
            )
        };
        let gutter = GutterStyle::default()
            .with_gap(px(space::MD))
            .with_line_number_font_size(px(typography::CODE - 1.0))
            .with_line_number_color(palette.muted.to_hsla())
            .with_active_line_number_color(palette.text.to_hsla());
        let mut raw_editor = Editor::new(&self.editor)
            .readonly(true)
            .bordered(!fill)
            .gutter_style(gutter)
            .aria_label(self.aria_label.clone())
            .text_size(px(typography::CODE))
            .line_height(px(typography::CODE_LINE_HEIGHT));
        raw_editor = if fill {
            raw_editor.h_full()
        } else {
            raw_editor.h(px(height))
        };
        let editor =
            editor_support::wrap_editor(&self.editor, raw_editor, self.parent_scroll.clone())
                .when(fill, |d| d.flex_1().h_full().min_h_0().flex().flex_col());
        let show_toolbar = (self.hovered || self.copied || editor_focused)
            && !self.text.is_empty()
            && !search_open;
        let editor_box = div()
            .id(self.box_id.clone())
            .relative()
            .w_full()
            .when(fill, |d| {
                d.flex_1().min_h(px(140.0)).h_full().flex().flex_col()
            })
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.hovered != *hovered {
                    this.hovered = *hovered;
                    cx.notify();
                }
            }))
            .child(editor)
            .when(show_toolbar, |d| {
                let copy_icon = if self.copied {
                    Icon::new(IconName::Check).text_color(palette.q_ok.to_hsla())
                } else {
                    Icon::new(IconName::Copy)
                };
                d.child(motion::fade_in(
                    div()
                        .absolute()
                        .top(px(space::XS))
                        .right(px(space::XXL))
                        .flex()
                        .items_center()
                        .gap(px(space::XXS))
                        .px(px(space::XS))
                        .py(px(space::XXS))
                        .rounded(px(radii::BUTTON))
                        .border_1()
                        .border_color(palette.line.to_hsla())
                        .bg(palette.raised.opacity(0.95).to_hsla())
                        .shadow_sm()
                        .child(
                            Button::new(self.wrap_id.clone())
                                .icon(IconName::TextWrap)
                                .ghost()
                                .small()
                                .cursor_pointer()
                                .selected(self.soft_wrap)
                                .tooltip(if self.soft_wrap {
                                    "Disable word wrap"
                                } else {
                                    "Enable word wrap"
                                })
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.toggle_wrap(window, cx)),
                                ),
                        )
                        .when(has_fold_candidates, |d| {
                            d.child(
                                Button::new(self.fold_id.clone())
                                    .icon(if has_folded_ranges {
                                        IconName::ChevronsUpDown
                                    } else {
                                        IconName::ChevronsDownUp
                                    })
                                    .ghost()
                                    .small()
                                    .cursor_pointer()
                                    .selected(has_folded_ranges)
                                    .tooltip(if has_folded_ranges {
                                        "Expand all blocks"
                                    } else {
                                        "Collapse nested blocks"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_fold(cx))),
                            )
                        })
                        .child(
                            Button::new(self.find_id.clone())
                                .icon(IconName::Search)
                                .ghost()
                                .small()
                                .cursor_pointer()
                                .tooltip("Find (⌘F)")
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.open_search(window, cx)),
                                ),
                        )
                        .when(self.show_copy, |d| {
                            d.child(
                                Button::new(self.copy_id.clone())
                                    .icon(copy_icon)
                                    .ghost()
                                    .small()
                                    .cursor_pointer()
                                    .tooltip(if self.copied { "Copied" } else { "Copy" })
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.copy(window, cx)),
                                    ),
                            )
                        }),
                    self.actions_id.clone(),
                    theme_motion::FAST_MS,
                ))
            });
        div()
            .relative()
            .w_full()
            .when(fill, |d| d.flex_1().min_h_0().h_full())
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .font_family(ui::mono_font(cx))
            .on_action(
                cx.listener(|this, _: &FocusSearch, window, cx| this.open_search(window, cx)),
            )
            .when(self.formatting, |d| {
                d.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .when(fill, |bar| {
                            bar.px(px(space::LG))
                                .py(px(space::SM))
                                .border_b_1()
                                .border_color(palette.line_subtle.to_hsla())
                                .bg(palette.raised.opacity(0.35).to_hsla())
                        })
                        .child(motion::pulse(
                            div()
                                .size(px(6.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(palette.accent.to_hsla()),
                            self.formatting_dot_id.clone(),
                            Animation::new(Duration::from_millis(theme_motion::PULSE_BUSY_MS))
                                .with_easing(pulsating_between(0.35, 1.0)),
                            0.7,
                            |dot, delta| dot.opacity(delta),
                        ))
                        .child(ui::muted("Formatting large body", &palette).text_size(px(11.0))),
                )
            })
            .child(editor_box)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_height_is_bounded() {
        assert_eq!(editor_height(0), MIN_EDITOR_HEIGHT);
        assert_eq!(editor_height(1), 36.0);
        assert_eq!(editor_height(3), 76.0);
        assert_eq!(editor_height(10_000), metrics::CODE_VIEW_MAX_HEIGHT);
    }
}
