//! Small presentational helpers shared by the inspector tabs (h3 headings, `dl` rows, pills,
//! mono text, callouts, disclosure headers). Everything here is display-only.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::Icon;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, ClipboardItem, Div, ElementId, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div,
};

use crate::bridge::Toast;
use crate::components::primitives;
use crate::state::GlobalAppStore;
use crate::theme::{Color, StreamglassPalette, metrics, radii, space, typography};

/// Hover group shared by every `dl` row: the row tints and its copy button appears together.
const DL_ROW_GROUP: &str = "inspector-dl-row";
/// Hover group shared by every table row (row tint on hover).
const TABLE_ROW_GROUP: &str = "inspector-table-row";

/// Width of the `dt` column in definition lists.
pub const DT_WIDTH: f32 = 110.0;
/// Default key column width for two-column inspector tables.
pub const KV_KEY_COL_DEFAULT: f32 = 190.0;

/// Responsive key column width for two-column inspector tables: 34% of the pane width,
/// clamped to `[110, 190]` and capped at 42% of the pane so values stay readable in narrow panes.
#[must_use]
pub fn kv_key_col_width(pane_width: Option<f32>) -> f32 {
    let Some(w) = pane_width.filter(|w| *w > 0.0) else {
        return KV_KEY_COL_DEFAULT;
    };
    let cap = (w * 0.42).max(96.0);
    (w * 0.34).clamp(110.0, KV_KEY_COL_DEFAULT).min(cap)
}

/// Monospace family resolved at theme setup.
#[must_use]
pub fn mono_font(cx: &App) -> SharedString {
    primitives::mono_font(cx)
}

/// Copy `text` to the clipboard and confirm with a toast (`toast` should start with `Copied`
/// so the toast gets the check icon). Works from any inspector view: the toast goes through the
/// shared store, so no panel entity is needed.
pub fn copy_with_toast(text: String, toast: impl Into<String>, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    if let Some(store) = cx.try_global::<GlobalAppStore>().map(|g| g.0.clone()) {
        let toast = toast.into();
        store.update(cx, |store, cx| {
            store.push_toast(Toast::new(toast), None);
            cx.notify();
        });
    }
}

/// Small icon button overlaid on the right edge of a row when the surrounding `group` is hovered
/// (or when focused by keyboard). Occupies no layout width at rest so values use the full row.
/// `id` must be unique within the window; the caller puts `.relative()` on the value/row
/// container and `.group(group)` on the row that should reveal it.
#[must_use]
pub fn hover_copy_button(
    id: impl Into<SharedString>,
    text: String,
    toast: String,
    group: &'static str,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let hover_fill = palette.hover.to_hsla();
    let backing = palette.raised.to_hsla();
    let border = palette.line.to_hsla();
    let id: SharedString = id.into();
    let aria_label: SharedString = format!("Copy ({toast})").into();
    primitives::focusable_button_inset(
        div()
            .id(id)
            .aria_label(aria_label)
            .absolute()
            .top(px(space::XXS))
            .right(px(space::XS))
            .size(px(metrics::CONTROL_SM))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(radii::INPUT))
            .border_1()
            .border_color(border)
            .bg(backing)
            .cursor_pointer()
            .invisible()
            .group_hover(group, |s| s.visible())
            .focus_visible(|s| s.visible())
            .hover(move |s| s.bg(hover_fill))
            .child(icon(IconName::Copy, metrics::ICON_SM, palette.muted))
            .tooltip(|window, cx| Tooltip::new("Copy").build(window, cx))
            .on_click(move |_, _, cx| copy_with_toast(text.clone(), toast.clone(), cx)),
        palette,
    )
}

/// `h3`: 11px, uppercase, muted. 12px above and 2px below; the parent column's gap adds the rest
/// of the rhythm, so a heading sits closer to the block it introduces than to the one before.
#[must_use]
pub fn h3(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    let text: SharedString = text.into();
    div()
        .pt(px(space::LG))
        .pb(px(space::XXS))
        .text_size(px(typography::H3))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.muted.to_hsla())
        .child(SharedString::from(text.to_uppercase()))
}

/// Standard HTTP reason phrase for compact Proxyman-style status pills (`200 OK`, `404 Not Found`).
#[must_use]
pub fn http_reason_phrase(code: u16) -> &'static str {
    match code {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// Format a status code with its standard HTTP reason phrase (e.g. `200 OK`).
#[must_use]
pub fn format_status_with_reason(code: u16) -> String {
    let reason = http_reason_phrase(code);
    if reason.is_empty() {
        code.to_string()
    } else {
        format!("{code} {reason}")
    }
}

/// Centered muted empty-pane label (e.g. `Empty Body`, `No Headers`), matching Proxyman's
/// calm empty pane state.
#[must_use]
pub fn empty_pane_label(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    let text: SharedString = text.into();
    div()
        .flex_1()
        .size_full()
        .min_h(px(96.0))
        .flex()
        .items_center()
        .justify_center()
        .px(px(space::XL))
        .text_center()
        .text_size(px(typography::BASE))
        .text_color(palette.muted.to_hsla())
        .child(text)
}

/// A `dl` container for rows built with [`dl_row`] / [`dl_row_element`].
#[must_use]
pub fn dl(rows: Vec<AnyElement>) -> Div {
    div().flex().flex_col().children(rows)
}

/// A table-framed `dl` container with crisp outer border around rows built with
/// [`dl_row`] / [`dl_row_element`].
#[must_use]
pub fn dl_boxed(rows: Vec<AnyElement>, palette: &StreamglassPalette) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
        .overflow_hidden()
        // Every row draws a bottom divider; pulling the list up by 1px pushes the last row's
        // divider under the clipped frame so it doesn't double the outer border.
        .child(div().flex().flex_col().mb(px(-1.0)).children(rows))
}

/// One `dt`/`dd` row styled as a crisp table row with vertical key/value divider.
#[must_use]
pub fn dl_row_element(
    label: AnyElement,
    value: AnyElement,
    palette: &StreamglassPalette,
) -> AnyElement {
    dl_row_inner(label, value, None, palette)
}

/// Like [`dl_row_element`], plus a copy button that appears while the row is hovered. `id` must
/// be unique within the window; `toast` is shown after copying (e.g. `Copied URL`).
#[must_use]
pub fn dl_row_copyable(
    id: impl Into<SharedString>,
    label: AnyElement,
    value: AnyElement,
    copy_text: impl Into<SharedString>,
    toast: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> AnyElement {
    let copy = (id.into(), copy_text.into(), toast.into());
    dl_row_inner(label, value, Some(copy), palette)
}

fn dl_row_inner(
    label: AnyElement,
    value: AnyElement,
    copy: Option<(SharedString, SharedString, SharedString)>,
    palette: &StreamglassPalette,
) -> AnyElement {
    let hover_fill = palette.hover.opacity(0.55).to_hsla();
    let copy_button = copy.map(|(id, text, toast)| {
        hover_copy_button(
            id,
            text.to_string(),
            toast.to_string(),
            DL_ROW_GROUP,
            palette,
        )
    });
    div()
        .group(DL_ROW_GROUP)
        .flex()
        .items_stretch()
        .min_w_0()
        .border_b_1()
        .border_color(palette.line_subtle.to_hsla())
        .child(
            div()
                .w(px(DT_WIDTH + 16.0))
                .flex_shrink_0()
                .px(px(space::MD))
                .py(px(space::SM))
                .border_r_1()
                .border_color(palette.line_subtle.to_hsla())
                .bg(palette.raised.opacity(0.35).to_hsla())
                .text_color(palette.text_secondary.to_hsla())
                .child(label),
        )
        .child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .flex()
                .items_start()
                .px(px(space::MD))
                .py(px(space::SM))
                .text_color(palette.text.to_hsla())
                .group_hover(DL_ROW_GROUP, move |s| s.bg(hover_fill))
                .child(div().flex_1().min_w_0().child(value))
                .children(copy_button),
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
    let copy_id: SharedString = format!("{id_prefix}-copy").into();
    let label: SharedString = label.into();
    let value: SharedString = value.into();
    let toast = format!("Copied {label}");
    dl_row_copyable(
        copy_id,
        selectable_text(label_id, label).into_any_element(),
        selectable_text(value_id, value.clone()).into_any_element(),
        value,
        toast,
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

/// Summary pill (`.summary-badge`, `style.css:362`): 18px tall, 0 8px padding, 999px radius,
/// 1px `--line-strong` border, `--raised` fill, 11px/600.
#[must_use]
pub fn pill(content: impl IntoElement, foreground: Color, palette: &StreamglassPalette) -> Div {
    div()
        .h(px(metrics::BADGE_HEIGHT))
        .px(px(space::MD))
        .flex()
        .items_center()
        .gap(px(space::XS))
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
    primitives::disclosure_header(id, label, open, palette, on_toggle).into_any_element()
}

/// Table-bordered grid (Proxyman style): outer 1px border, shaded header row, vertical column
/// dividers, and subtle zebra-striped rows.
#[must_use]
pub fn table(columns: &[&str], rows: Vec<Vec<AnyElement>>, palette: &StreamglassPalette) -> Div {
    let col_count = columns.len();
    let row_count = rows.len();
    let is_two_col = col_count == 2;
    let header = div()
        .flex()
        .h(px(metrics::COLUMN_HEADING_HEIGHT))
        .items_stretch()
        .bg(palette.raised.to_hsla())
        .border_b_1()
        .border_color(palette.line.to_hsla())
        .text_size(px(typography::COLUMN_HEADING))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.text_secondary.to_hsla())
        .children(columns.iter().enumerate().map(|(ci, c)| {
            let mut cell = div()
                .min_w_0()
                .flex()
                .items_center()
                .px(px(space::MD))
                .child(SharedString::from((*c).to_string()));
            if is_two_col && ci == 0 {
                cell = cell.w(px(KV_KEY_COL_DEFAULT)).flex_shrink_0();
            } else {
                cell = cell.flex_1();
            }
            if ci + 1 < col_count {
                cell = cell
                    .border_r_1()
                    .border_color(palette.line_subtle.to_hsla());
            }
            cell
        }));
    div()
        .flex()
        .flex_col()
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
        .overflow_hidden()
        .child(header)
        .children(rows.into_iter().enumerate().map(|(ri, cells)| {
            let cell_count = cells.len();
            let mut row = div()
                .group(TABLE_ROW_GROUP)
                .flex()
                .items_stretch()
                .when(ri % 2 == 1, |d| {
                    d.bg(palette.raised.opacity(0.28).to_hsla())
                })
                .group_hover(TABLE_ROW_GROUP, |s| {
                    s.bg(palette.hover.opacity(0.55).to_hsla())
                });
            if ri + 1 < row_count {
                row = row.border_b_1().border_color(palette.line_subtle.to_hsla());
            }
            row.children(cells.into_iter().enumerate().map(|(ci, cell)| {
                let mut td = div()
                    .min_w_0()
                    .px(px(space::MD))
                    .py(px(space::XS))
                    .child(cell);
                if is_two_col && ci == 0 {
                    td = td.w(px(KV_KEY_COL_DEFAULT)).flex_shrink_0();
                } else {
                    td = td.flex_1();
                }
                if ci + 1 < cell_count {
                    td = td.border_r_1().border_color(palette.line_subtle.to_hsla());
                }
                td
            }))
        }))
}

/// Full-pane table with a sticky column header row that stays pinned while rows scroll underneath.
#[must_use]
pub fn sticky_table(
    scroll_id: &'static str,
    scroll: &ScrollHandle,
    columns: &[&str],
    rows: Vec<Vec<AnyElement>>,
    palette: &StreamglassPalette,
) -> Div {
    let col_count = columns.len();
    let row_count = rows.len();
    let is_two_col = col_count == 2;
    let header = div()
        .flex_none()
        .h(px(metrics::COLUMN_HEADING_HEIGHT))
        .flex()
        .items_stretch()
        .bg(palette.raised.to_hsla())
        .border_b_1()
        .border_color(palette.line.to_hsla())
        .text_size(px(typography::COLUMN_HEADING))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.text_secondary.to_hsla())
        .children(columns.iter().enumerate().map(|(ci, c)| {
            let mut cell = div()
                .min_w_0()
                .flex()
                .items_center()
                .px(px(space::LG))
                .child(SharedString::from((*c).to_string()));
            if is_two_col && ci == 0 {
                cell = cell.w(px(KV_KEY_COL_DEFAULT)).flex_shrink_0();
            } else {
                cell = cell.flex_1();
            }
            if ci + 1 < col_count {
                cell = cell
                    .border_r_1()
                    .border_color(palette.line_subtle.to_hsla());
            }
            cell
        }));
    let body = div()
        .id(scroll_id)
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .restrict_scroll_to_axis()
        .track_scroll(scroll)
        .child(div().flex().flex_col().w_full().pb(px(space::MD)).children(
            rows.into_iter().enumerate().map(|(ri, cells)| {
                let cell_count = cells.len();
                let mut row = div()
                    .group(TABLE_ROW_GROUP)
                    .flex()
                    .items_stretch()
                    .when(ri % 2 == 1, |d| {
                        d.bg(palette.raised.opacity(0.28).to_hsla())
                    })
                    .group_hover(TABLE_ROW_GROUP, |s| {
                        s.bg(palette.hover.opacity(0.55).to_hsla())
                    });
                if ri + 1 < row_count {
                    row = row.border_b_1().border_color(palette.line_subtle.to_hsla());
                }
                row.children(cells.into_iter().enumerate().map(|(ci, cell)| {
                    let mut td = div()
                        .min_w_0()
                        .px(px(space::LG))
                        .py(px(space::XS))
                        .child(cell);
                    if is_two_col && ci == 0 {
                        td = td.w(px(KV_KEY_COL_DEFAULT)).flex_shrink_0();
                    } else {
                        td = td.flex_1();
                    }
                    if ci + 1 < cell_count {
                        td = td.border_r_1().border_color(palette.line_subtle.to_hsla());
                    }
                    td
                }))
            }),
        ));
    div()
        .flex_1()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(palette.panel.to_hsla())
        .child(header)
        .child(body)
}

/// Centered empty state (`.small-empty`): icon, optional heading, text. The text is centred and
/// wraps inside a readable width so a narrow inspector never clips it.
#[must_use]
pub fn empty_state(
    icon_name: IconName,
    heading: Option<&str>,
    text: &str,
    palette: &StreamglassPalette,
) -> Div {
    empty_state_opt(
        icon_name,
        heading,
        (!text.is_empty()).then_some(text),
        palette,
    )
}

/// Centered empty state with optional heading and optional detail line.
#[must_use]
pub fn empty_state_opt(
    icon_name: IconName,
    heading: Option<&str>,
    detail: Option<&str>,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(space::SM))
        .px(px(space::XL))
        .py(px(space::XXXL + space::MD))
        .text_center()
        .text_color(palette.muted.to_hsla())
        .child(icon(icon_name, 20.0, palette.muted))
        .when_some(heading, |d, h| {
            d.child(
                div()
                    .text_size(px(typography::H2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text.to_hsla())
                    .child(SharedString::from(h.to_string())),
            )
        })
        .when_some(detail, |d, text| {
            d.child(
                div()
                    .max_w(px(280.0))
                    .child(SharedString::from(text.to_string())),
            )
        })
}
