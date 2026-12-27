//! Keyboard shortcut sheet (`ShortcutSheet.tsx`, spec §3.J, corrected per §K).
//!
//! `top: 10vh`, `min(720px, 100vw - 40px)`, max 80vh, scrolling. A 44px header "Keyboard
//! shortcuts" with ×, then the groups of [`crate::actions::SHORTCUTS`] in two columns (one
//! below 600px), each row a label and its `kbd` glyphs. Esc, × or a backdrop click close it.

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::OverlayHost;
use crate::actions::{SHORTCUTS, ShortcutGroup, ShortcutSpec};
use crate::components::focus_ring_shadow;
use crate::theme::{metrics, radii, space};
use crate::windows::ui;

/// `(group, rows)` in [`ShortcutGroup::ALL`] order, empty groups dropped.
#[must_use]
pub fn grouped() -> Vec<(ShortcutGroup, Vec<&'static ShortcutSpec>)> {
    ShortcutGroup::ALL
        .iter()
        .map(|g| {
            (
                *g,
                SHORTCUTS
                    .iter()
                    .filter(|s| s.group == *g)
                    .collect::<Vec<_>>(),
            )
        })
        .filter(|(_, rows)| !rows.is_empty())
        .collect()
}

/// Tokenize a shortcut spec string into kbd glyphs and muted separators (`"or"` / `"/"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyToken<'a> {
    Key(&'a str),
    Separator(&'a str),
}

/// Split shortcut text while marking `"or"` and `"/"` as muted prose rather than keycaps.
#[must_use]
pub fn tokenize_keys(keys: &str) -> Vec<KeyToken<'_>> {
    keys.split_whitespace()
        .map(|part| match part {
            "or" | "/" => KeyToken::Separator(part),
            key => KeyToken::Key(key),
        })
        .collect()
}

/// Column index (0 or 1) for a shortcut group so both columns stay visually balanced.
#[must_use]
pub fn column_for_group(group: ShortcutGroup) -> usize {
    match group {
        ShortcutGroup::General | ShortcutGroup::Capture | ShortcutGroup::Inspector => 0,
        ShortcutGroup::Table
        | ShortcutGroup::Rules
        | ShortcutGroup::Tools
        | ShortcutGroup::Editor => 1,
    }
}

impl OverlayHost {
    pub(super) fn render_shortcut_sheet(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let viewport = window.viewport_size();
        let columns = if zoom::logical(viewport.width) >= 600.0 {
            2
        } else {
            1
        };
        let mut grid = div().flex().gap(px(space::XXXL)).p(px(space::XL));
        let mut cols: Vec<Div> = (0..columns)
            .map(|_| {
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(space::XXL))
            })
            .collect();
        for (group, rows) in grouped() {
            let group_el = div()
                .flex()
                .flex_col()
                .child(ui::h3(group.label(), &p).mt(px(0.0)))
                .children(rows.into_iter().map(|s| {
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(space::LG))
                        // `dl > div`: 4px 0 with a subtle hairline.
                        .py(px(space::XS))
                        .border_b_1()
                        .border_color(p.line_subtle.to_hsla())
                        .text_size(px(12.0))
                        .child(div().min_w(px(0.0)).child(s.label))
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(space::XS))
                                .children(tokenize_keys(s.keys).into_iter().map(|tok| {
                                    match tok {
                                        KeyToken::Key(k) => {
                                            ui::kbd(SharedString::from(k), &p).into_any_element()
                                        }
                                        KeyToken::Separator(sep) => div()
                                            .text_size(px(11.0))
                                            .text_color(p.muted.to_hsla())
                                            .child(SharedString::from(sep))
                                            .into_any_element(),
                                    }
                                })),
                        )
                }));
            let col_idx = if columns == 1 {
                0
            } else {
                column_for_group(group)
            };
            let c = &mut cols[col_idx];
            *c = std::mem::replace(c, div()).child(group_el);
        }
        for c in cols {
            grid = grid.child(c);
        }
        let closing = self.rendering_closing_gen.is_some();
        let dialog = Self::dialog_card(metrics::SHORTCUT_SHEET_WIDTH, !closing, window, cx)
            .max_h(viewport.height * 0.8)
            .child(
                div()
                    .h(px(metrics::SHORTCUT_SHEET_HEADER))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(space::XL))
                    .border_b_1()
                    .border_color(p.line.to_hsla())
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Keyboard shortcuts"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .child(ui::kbd("esc", &p))
                            // `.icon-button`: a 26px rounded hover box around the Lucide `X`.
                            .child(
                                div()
                                    .id("shortcut-sheet-close")
                                    .size(px(26.0))
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(radii::BUTTON))
                                    .child(ui::icon(IconName::X, 14.0, p.muted))
                                    .when(!closing, |d| {
                                        d.track_focus(&self.sheet_close_focus)
                                            .tab_index(0)
                                            .focus_visible(|s| s.shadow(focus_ring_shadow(&p)))
                                            .cursor_pointer()
                                            .hover(|s| s.bg(p.hover.to_hsla()))
                                            .active(|s| s.bg(p.line.to_hsla()))
                                            .on_click(|_, _, cx| super::dismiss(cx))
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .id("shortcut-sheet-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .child(grid),
            );
        if closing {
            return div()
                .absolute()
                .inset_0()
                .child(self.present_dialog(
                    dialog,
                    Some(viewport.height * metrics::SHORTCUT_SHEET_TOP_VH),
                    |_, _, _| {},
                    cx,
                ))
                .into_any_element();
        }
        div()
            .absolute()
            .inset_0()
            .track_focus(&self.focus)
            .tab_stop(false)
            .tab_group()
            .on_key_down(cx.listener(|_, event: &KeyDownEvent, _, cx| {
                if !event.keystroke.modifiers.modified() && event.keystroke.key == "escape" {
                    super::dismiss(cx);
                    cx.stop_propagation();
                }
            }))
            .child(self.present_dialog(
                dialog,
                Some(viewport.height * metrics::SHORTCUT_SHEET_TOP_VH),
                |_, _, cx| super::dismiss(cx),
                cx,
            ))
            .focus_trap(
                SharedString::from(format!("sheet-trap-{}", self.overlay_epoch)),
                &self.focus,
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_cover_every_shortcut_in_order() {
        let groups = grouped();
        assert_eq!(
            groups.iter().map(|(g, _)| *g).collect::<Vec<_>>(),
            ShortcutGroup::ALL.to_vec()
        );
        assert_eq!(
            groups.iter().map(|(_, r)| r.len()).sum::<usize>(),
            SHORTCUTS.len()
        );
        assert_eq!(groups[0].1[0].keys, "⌘K");
    }

    #[test]
    fn key_tokens_separate_alternatives_from_keycaps() {
        assert_eq!(
            tokenize_keys("⌘⌫ or ⌫"),
            vec![
                KeyToken::Key("⌘⌫"),
                KeyToken::Separator("or"),
                KeyToken::Key("⌫"),
            ]
        );
        assert_eq!(
            tokenize_keys("⌘↑ / ⌘↓"),
            vec![
                KeyToken::Key("⌘↑"),
                KeyToken::Separator("/"),
                KeyToken::Key("⌘↓"),
            ]
        );
    }

    #[test]
    fn shortcut_sheet_columns_are_balanced() {
        let groups = grouped();
        let col0: usize = groups
            .iter()
            .filter(|(g, _)| column_for_group(*g) == 0)
            .map(|(_, r)| r.len())
            .sum();
        let col1: usize = groups
            .iter()
            .filter(|(g, _)| column_for_group(*g) == 1)
            .map(|(_, r)| r.len())
            .sum();
        assert!(col0 > 0 && col1 > 0);
        assert!(col0.abs_diff(col1) <= 10, "{col0} vs {col1}");
    }
}
