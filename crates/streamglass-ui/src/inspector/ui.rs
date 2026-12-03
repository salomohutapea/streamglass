//! Small presentational helpers shared by the inspector tabs (h3 headings, `dl` rows, pills,
//! mono text, callouts, disclosure headers). Everything here is display-only.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::Icon;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use crate::components::primitives;
use crate::theme::{Color, StreamglassPalette, radii, typography};

/// Width of the `dt` column in definition lists.
pub const DT_WIDTH: f32 = 110.0;

/// Monospace family resolved at theme setup.
#[must_use]
pub fn mono_font(cx: &App) -> SharedString {
    primitives::mono_font(cx)
}

/// `h3`: 11px, uppercase, muted, 20/10 margin.
#[must_use]
pub fn h3(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    let text: SharedString = text.into();
    div()
        .pt(px(12.0))
        .pb(px(2.0))
        .text_size(px(typography::H3))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.muted.to_hsla())
        .child(SharedString::from(text.to_uppercase()))
}

/// A `dl` container for rows built with [`dl_row`] / [`dl_row_element`].
#[must_use]
pub fn dl(rows: Vec<AnyElement>) -> Div {
    div().flex().flex_col().gap(px(5.0)).children(rows)
}

/// One `dt`/`dd` row with element contents.
#[must_use]
pub fn dl_row_element(
    label: AnyElement,
    value: AnyElement,
    palette: &StreamglassPalette,
) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(10.0))
        .min_w_0()
        .child(
            div()
                .w(px(DT_WIDTH))
                .flex_shrink_0()
                .text_color(palette.text_secondary.to_hsla())
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(palette.text.to_hsla())
                .child(value),
        )
        .into_any_element()
}

/// One `dt`/`dd` row with text contents (the value wraps anywhere).
#[must_use]
pub fn dl_row(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> AnyElement {
    let label: SharedString = label.into();
    let value: SharedString = value.into();
    dl_row_element(
        div().child(label).into_any_element(),
        div().child(value).into_any_element(),
        palette,
    )
}

/// Monospace text (`code`).
#[must_use]
pub fn mono(text: impl Into<SharedString>, cx: &App) -> Div {
    let text: SharedString = text.into();
    div()
        .font_family(mono_font(cx))
        .text_size(px(typography::CODE - 1.0))
        .child(text)
}

/// Muted paragraph.
#[must_use]
pub fn muted(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    primitives::muted(text, palette)
}

/// `.error-text`.
#[must_use]
pub fn error_text(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    let text: SharedString = text.into();
    div().text_color(palette.danger.to_hsla()).child(text)
}

/// Selectable plain text inheriting font/color from its parent `div()`.
#[must_use]
pub fn selectable_text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .cursor_text()
        .child(SelectableText::new(id, text))
}

/// Selectable monospace text (`code`).
#[must_use]
pub fn selectable_mono(id: impl Into<ElementId>, text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .font_family(mono_font(cx))
        .text_size(px(typography::CODE - 1.0))
        .min_w_0()
        .cursor_text()
        .child(SelectableText::new(id, text))
}

/// One `dt`/`dd` row with selectable label (`{id_prefix}-k`) and value (`{id_prefix}-v`).
#[must_use]
pub fn selectable_dl_row(
    id_prefix: &str,
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> AnyElement {
    let label_id: SharedString = format!("{id_prefix}-k").into();
    let value_id: SharedString = format!("{id_prefix}-v").into();
    dl_row_element(
        selectable_text(label_id, label).into_any_element(),
        selectable_text(value_id, value).into_any_element(),
        palette,
    )
}

/// Selectable muted paragraph.
#[must_use]
pub fn selectable_muted(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> Div {
    selectable_text(id, text).text_color(palette.muted.to_hsla())
}

/// Selectable `.error-text`.
#[must_use]
pub fn selectable_error_text(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> Div {
    selectable_text(id, text).text_color(palette.danger.to_hsla())
}

/// Summary pill (`.summary-badge`, `style.css:362`): 20px tall, 0 8px padding, 999px radius,
/// 1px `--line-strong` border, `--raised` fill, 10px/600.
#[must_use]
pub fn pill(content: impl IntoElement, foreground: Color, palette: &StreamglassPalette) -> Div {
    div()
        .h(px(20.0))
        .px(px(8.0))
        .flex()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .rounded(px(radii::PILL))
        .border_1()
        .border_color(palette.line_strong.to_hsla())
        .bg(palette.raised.to_hsla())
        .text_size(px(typography::INSPECTOR_PILL))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(foreground.to_hsla())
        .child(content)
}

/// A bordered card (`.custom-fields`, `.breakpoint`, …).
#[must_use]
pub fn card(palette: &StreamglassPalette) -> Div {
    primitives::card(palette)
}

/// Lucide icon at a fixed size.
#[must_use]
pub fn icon(name: IconName, size: f32, color: Color) -> Icon {
    primitives::icon(name, size, color)
}

/// `<summary>` row of a disclosure: chevron + label, toggled by the caller.
#[must_use]
pub fn disclosure_header(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    open: bool,
    palette: &StreamglassPalette,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let id: SharedString = id.into();
    let label: SharedString = label.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(4.0))
        .py(px(4.0))
        .cursor_pointer()
        .text_color(palette.text_secondary.to_hsla())
        .hover(|s| s.text_color(palette.text.to_hsla()))
        .child(icon(
            if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            12.0,
            palette.muted,
        ))
        .child(label)
        .on_click(on_toggle)
        .into_any_element()
}

/// Two-column pair table (`.structured-table`): header row plus rows of cells.
#[must_use]
pub fn table(columns: &[&str], rows: Vec<Vec<AnyElement>>, palette: &StreamglassPalette) -> Div {
    let header = div()
        .flex()
        .gap(px(8.0))
        .pb(px(3.0))
        .border_b_1()
        .border_color(palette.line.to_hsla())
        .text_size(px(typography::COLUMN_HEADING))
        .text_color(palette.text_secondary.to_hsla())
        .children(columns.iter().map(|c| {
            div()
                .flex_1()
                .min_w_0()
                .child(SharedString::from((*c).to_string()))
        }));
    div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(header)
        .children(rows.into_iter().map(|cells| {
            div()
                .flex()
                .gap(px(8.0))
                .py(px(2.0))
                .border_b_1()
                .border_color(palette.line_subtle.to_hsla())
                .children(
                    cells
                        .into_iter()
                        .map(|cell| div().flex_1().min_w_0().child(cell)),
                )
        }))
}

/// Centered empty state (`.small-empty`): icon, optional heading, text.
#[must_use]
pub fn empty_state(
    icon_name: IconName,
    heading: Option<&str>,
    text: &str,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .py(px(32.0))
        .text_color(palette.muted.to_hsla())
        .child(icon(icon_name, 22.0, palette.muted))
        .when_some(heading, |d, h| {
            d.child(
                div()
                    .text_size(px(typography::H2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text.to_hsla())
                    .child(SharedString::from(h.to_string())),
            )
        })
        .child(SharedString::from(text.to_string()))
}
