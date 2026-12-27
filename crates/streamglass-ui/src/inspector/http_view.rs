//! Request and Response tabs (port of `RequestStructured`, `ResponseStructured`, the raw
//! `JsonViewer` body, `Headers` and `DecodedInspector`).
//!
//! Read-only: bodies render in [`super::CodeViewer`] panes that reject input. The decode
//! panel invokes [`crate::bridge::UiBackendBridge::decode_record`] on the background executor
//! (so engine-held session keys for AES codecs work) and shows the result read-only; nothing is
//! written back to the record or the flow.

use std::borrow::Cow;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonRounded, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement,
    ObjectFit, ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, StyledImage as _, Window, div, img,
};
use streamglass_core::{BodySide, CaptureRecord, HttpMessage};

use super::code_view::CodeViewer;
use super::http_structure::{self, Pair, RequestStructure, SetCookie, format_size};
use super::{BodyMode, InspectorPanel, ui};
use crate::bridge;
use crate::state::InspectorTab;
use crate::theme::{ActiveStreamglassTheme, StreamglassPalette, metrics, radii, space, typography};

/// Longest side of the response image preview.
const IMAGE_MAX: f32 = 320.0;
/// Comfortable line height for wrapped monospace key/value cells.
const KV_LINE_HEIGHT: f32 = 17.0;
/// Comfortable line height for raw HTTP wire lines.
const RAW_LINE_HEIGHT: f32 = 18.0;
/// Hover group name for key/value table rows.
const KV_ROW_GROUP: &str = "insp-kv-row";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum MessageSide {
    Request,
    Response,
}

/// Extract `/path?query` from a URL for raw HTTP request formatting.
fn raw_request_target(url: &str) -> &str {
    if let Some(scheme_end) = url.find("://") {
        let after_scheme = &url[scheme_end + 3..];
        if let Some(slash) = after_scheme.find('/') {
            return &after_scheme[slash..];
        }
        return "/";
    }
    if url.is_empty() { "/" } else { url }
}

fn http_version_label(record: &CaptureRecord) -> &str {
    record
        .extra
        .get("httpVersion")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("HTTP/1.1")
}

/// Notice shown above the inspector body viewer for disk-spilled bodies or truncated previews.
#[must_use]
pub fn body_preview_notice(message: &HttpMessage, full_loaded: bool) -> Option<String> {
    if message.has_stored_body() {
        let total = message
            .size
            .or(message.body_bytes)
            .or(message.encoded_size)
            .map(|b| format_size(Some(b as f64)));
        if full_loaded {
            let size_part = total.map(|s| format!(" ({s})")).unwrap_or_default();
            return Some(format!(
                "Loaded full body{size_part} from disk. Body editing via breakpoints/rules is unavailable for bodies over 8 MiB."
            ));
        }
        let preview_bytes = message
            .body_preview_bytes
            .unwrap_or_else(|| message.body_preview.as_deref().map_or(0, str::len) as u64);
        let preview_part = if preview_bytes > 0 {
            format!("first {}", format_size(Some(preview_bytes as f64)))
        } else {
            "preview".to_string()
        };
        let total_part = total
            .map(|s| format!(" of {s} stored on disk"))
            .unwrap_or_else(|| " (full body stored on disk)".to_string());
        return Some(format!(
            "Showing {preview_part}{total_part}. Body editing via breakpoints/rules is unavailable for bodies over 8 MiB."
        ));
    }
    if message.body_unavailable.unwrap_or(false)
        && message
            .body_preview
            .as_deref()
            .is_some_and(|p| !p.is_empty())
    {
        let preview_bytes = message
            .body_preview_bytes
            .unwrap_or_else(|| message.body_preview.as_deref().map_or(0, str::len) as u64);
        let total_part = message
            .body_bytes
            .or(message.size)
            .or(message.encoded_size)
            .map(|b| format!(" of {}", format_size(Some(b as f64))))
            .unwrap_or_default();
        return Some(format!(
            "Truncated preview of the first {}{total_part}. Full body was forwarded unchanged and not retained.",
            format_size(Some(preview_bytes as f64)),
        ));
    }
    None
}

/// Button label for lazy-loading a disk-spilled body (e.g. `"Load full body (40.0 MB)"`).
#[must_use]
pub fn load_full_body_label(message: &HttpMessage) -> String {
    match message.size.or(message.body_bytes).or(message.encoded_size) {
        Some(bytes) if bytes > 0 => format!("Load full body ({})", format_size(Some(bytes as f64))),
        _ => "Load full body".to_string(),
    }
}

/// Render a capture's request in raw HTTP wire format (`METHOD /path HTTP/1.1\nHeaders\n\nBody`).
#[must_use]
pub(crate) fn format_raw_request(record: &CaptureRecord) -> String {
    let proto = http_version_label(record);
    let target = raw_request_target(&record.url);
    let mut out = format!("{} {} {proto}\n", record.method, target);
    if let Some(req) = &record.request {
        for (name, value) in &req.headers {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push('\n');
        }
        if req.has_stored_body() {
            if let Some(preview) = req.body_preview.as_deref().filter(|p| !p.is_empty()) {
                out.push('\n');
                out.push_str(preview);
                out.push_str("\n\n[Showing preview; full body stored on disk]");
            } else {
                out.push_str("\n[Full request body stored on disk]");
            }
        } else if req.body_unavailable.unwrap_or(false) {
            if let Some(preview) = req.body_preview.as_deref().filter(|p| !p.is_empty()) {
                out.push('\n');
                out.push_str(preview);
                out.push_str("\n\n[Truncated preview; full request body not retained]");
            } else {
                out.push_str("\n[Request body not retained; forwarded in full]");
            }
        } else if !req.body.is_empty() {
            out.push('\n');
            out.push_str(&req.body);
        }
    }
    out
}

/// Render a capture's response in raw HTTP wire format (`HTTP/1.1 200 OK\nHeaders\n\nBody`).
#[must_use]
pub(crate) fn format_raw_response(record: &CaptureRecord) -> String {
    let Some(resp) = &record.response else {
        return String::new();
    };
    let proto = http_version_label(record);
    let status = resp.status_code.or(record.status_code).unwrap_or(0);
    let mut out = if status > 0 {
        format!("{proto} {}\n", ui::format_status_with_reason(status))
    } else {
        format!("{proto}\n")
    };
    for (name, value) in &resp.headers {
        out.push_str(name);
        out.push_str(": ");
        out.push_str(value);
        out.push('\n');
    }
    if resp.has_stored_body() {
        if let Some(preview) = resp.body_preview.as_deref().filter(|p| !p.is_empty()) {
            out.push('\n');
            out.push_str(preview);
            out.push_str("\n\n[Showing preview; full body stored on disk]");
        } else {
            out.push_str("\n[Full response body stored on disk]");
        }
    } else if resp.body_unavailable.unwrap_or(false) {
        if let Some(preview) = resp.body_preview.as_deref().filter(|p| !p.is_empty()) {
            out.push('\n');
            out.push_str(preview);
            out.push_str("\n\n[Truncated preview; full response body not retained]");
        } else {
            out.push_str("\n[Response body not retained; forwarded in full]");
        }
    } else if !resp.body.is_empty() {
        out.push('\n');
        out.push_str(&resp.body);
    }
    out
}

/// Parse a single `SetCookie` into Proxyman-style `(attribute_key, value)` child rows
/// (`HttpOnly`, `SameSite`, `Partitioned`, `Secure`, `Path`, `Domain`, `Expires`).
#[must_use]
pub(crate) fn set_cookie_attribute_rows(cookie: &SetCookie) -> Vec<(&'static str, String)> {
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    let has_flag = |needle: &str| cookie.flags.iter().any(|f| f.eq_ignore_ascii_case(needle));
    if has_flag("httponly") {
        rows.push(("HttpOnly", "True".to_string()));
    }
    if let Some(same_site) = cookie.flags.iter().find_map(|f| {
        let (k, v) = f.split_once('=')?;
        k.eq_ignore_ascii_case("samesite").then(|| v.to_string())
    }) {
        rows.push(("SameSite", same_site));
    }
    if has_flag("partitioned") {
        rows.push(("Partitioned", "True".to_string()));
    }
    if has_flag("secure") {
        rows.push(("Secure", "True".to_string()));
    }
    if !cookie.path.is_empty() {
        rows.push(("Path", cookie.path.clone()));
    }
    if !cookie.domain.is_empty() {
        rows.push(("Domain", cookie.domain.clone()));
    }
    if !cookie.expires.is_empty() {
        rows.push(("Expires", cookie.expires.clone()));
    }
    rows
}

/// Cap inline selectable raw body rendering so multi-megabyte payloads never stall layout.
const RAW_BODY_INLINE_CAP: usize = 128 * 1024;

/// Body text for a Raw tab: the full body loaded from disk, else the retained body, else its
/// preview. The flag is `true` when nothing can be shown because the body was not retained.
pub(super) fn raw_body_text<'a>(
    message: &'a HttpMessage,
    loaded: Option<&'a str>,
) -> (Option<&'a str>, bool) {
    let body = loaded
        .or_else(|| (!message.body.is_empty()).then_some(message.body.as_str()))
        .or_else(|| message.body_preview.as_deref().filter(|p| !p.is_empty()));
    let unavailable = message.body_unavailable.unwrap_or(false) && body.is_none();
    (body, unavailable)
}

fn missing_response_state<'a>(
    record: &'a CaptureRecord,
    loaded: bool,
    load_error: Option<&'a str>,
    complete_glyph: IconName,
    complete_label: &'a str,
) -> (IconName, &'a str, Option<&'a str>) {
    if !loaded && load_error.is_some() {
        return (IconName::CircleAlert, "Unavailable", load_error);
    }
    match record.state.as_str() {
        "error" => (
            IconName::CircleAlert,
            "Request failed",
            record
                .error
                .as_deref()
                .filter(|e| !e.is_empty())
                .or(Some("No response was received before the request failed.")),
        ),
        "interrupted" => (
            IconName::CircleAlert,
            "Request interrupted",
            record
                .interruption_reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .or(Some(
                    "The connection was interrupted before a response arrived.",
                )),
        ),
        _ if !loaded => (IconName::Clock, "Loading", None),
        "complete" => (complete_glyph, complete_label, None),
        _ => (IconName::Clock, "Waiting for response", None),
    }
}

fn empty_pane(
    glyph: IconName,
    label: &str,
    detail: Option<&str>,
    palette: &StreamglassPalette,
) -> AnyElement {
    div()
        .flex_1()
        .size_full()
        .min_h(px(96.0))
        .flex()
        .items_center()
        .justify_center()
        .child(ui::empty_state_opt(glyph, Some(label), detail, palette))
        .into_any_element()
}

fn decode_callout(
    id: &'static str,
    glyph: IconName,
    tone: crate::theme::Color,
    text: String,
    palette: &StreamglassPalette,
) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(space::SM))
        .px(px(space::MD))
        .py(px(space::SM))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(tone.mix(palette.line, 40.0).to_hsla())
        .bg(tone.mix(palette.bg, 10.0).to_hsla())
        .child(div().pt(px(1.0)).child(ui::icon(glyph, 13.0, tone)))
        .child(
            ui::selectable_text(id, text)
                .flex_1()
                .min_w_0()
                .text_size(px(11.0))
                .line_height(px(16.0))
                .text_color(tone.to_hsla()),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_raw_http_view(
    id_prefix: &'static str,
    start_line: AnyElement,
    headers: &[(String, String)],
    body: Option<&str>,
    body_unavailable: bool,
    body_viewer: Option<&gpui_kit::Entity<CodeViewer>>,
    raw_copy_text: String,
    cx: &mut Context<InspectorPanel>,
) -> AnyElement {
    let palette = ActiveStreamglassTheme::palette(cx);
    let key_color = palette.q_get.to_hsla();
    let val_color = palette.q_delete.mix(palette.q_post, 45.0).to_hsla();
    let mono = ui::mono_font(cx);

    let header_lines = headers.iter().enumerate().map(|(i, (name, value))| {
        div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .min_w_0()
            .line_height(px(RAW_LINE_HEIGHT))
            .child(
                ui::selectable_text(format!("{id_prefix}-hk-{i}"), format!("{name}: "))
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_size(px(typography::CODE - 0.5))
                    .text_color(key_color),
            )
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-hv-scroll-{i}")))
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .child(
                        ui::selectable_text(format!("{id_prefix}-hv-{i}"), value.clone())
                            .font_family(mono.clone())
                            .text_size(px(typography::CODE - 0.5))
                            .text_color(val_color),
                    ),
            )
            .into_any_element()
    });

    let has_body = body.is_some_and(|b| !b.is_empty());
    let use_viewer = !body_unavailable && has_body && body_viewer.is_some();

    let body_el: Option<AnyElement> = if body_unavailable {
        Some(
            div()
                .mt(px(space::MD))
                .pt(px(space::MD))
                .border_t_1()
                .border_color(palette.line_subtle.to_hsla())
                .child(
                    ui::selectable_muted(
                        format!("{id_prefix}-body-unavail"),
                        "[Body not retained; forwarded in full]",
                        &palette,
                    )
                    .font_family(mono.clone())
                    .text_size(px(typography::CODE - 0.5))
                    .line_height(px(RAW_LINE_HEIGHT)),
                )
                .into_any_element(),
        )
    } else if use_viewer {
        body_viewer.map(|viewer| {
            div()
                .flex_1()
                .min_h(px(160.0))
                .min_w_0()
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(palette.line.to_hsla())
                .child(viewer.clone())
                .into_any_element()
        })
    } else if let Some(text) = body.filter(|b| !b.is_empty()) {
        let display = if text.len() > RAW_BODY_INLINE_CAP {
            let mut end = RAW_BODY_INLINE_CAP;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            format!(
                "{}\n\n… [truncated in Raw preview at {}; full body available in Body tab / Copy]",
                &text[..end],
                format_size(Some(text.len() as f64)),
            )
        } else {
            text.to_string()
        };
        Some(
            div()
                .id(SharedString::from(format!("{id_prefix}-body-scroll")))
                .mt(px(space::MD))
                .pt(px(space::MD))
                .border_t_1()
                .border_color(palette.line_subtle.to_hsla())
                .overflow_x_scroll()
                .child(
                    ui::selectable_text(format!("{id_prefix}-body"), display)
                        .font_family(mono.clone())
                        .text_size(px(typography::CODE - 0.5))
                        .line_height(px(RAW_LINE_HEIGHT))
                        .text_color(palette.text.to_hsla()),
                )
                .into_any_element(),
        )
    } else {
        None
    };

    let copy_btn = Button::new(SharedString::from(format!("{id_prefix}-copy")))
        .icon(IconName::Copy)
        .label("Copy")
        .ghost()
        .xsmall()
        .cursor_pointer()
        .tooltip("Copy raw HTTP message")
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(raw_copy_text.clone()));
            this.toast("Copied raw HTTP".into(), cx);
        }));

    if use_viewer {
        return div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("{id_prefix}-headers-scroll")))
                    .flex_none()
                    .max_h(px(260.0))
                    .overflow_y_scroll()
                    .restrict_scroll_to_axis()
                    .px(px(space::LG))
                    .py(px(space::MD))
                    .flex()
                    .flex_col()
                    .gap(px(space::XXS))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(space::MD))
                            .pb(px(space::XS))
                            .child(div().flex_1().min_w_0().child(start_line))
                            .child(div().flex_shrink_0().child(copy_btn)),
                    )
                    .children(header_lines),
            )
            .children(body_el)
            .into_any_element();
    }

    div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(space::XXS))
        .px(px(space::LG))
        .py(px(space::MD))
        .pb(px(space::XL))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(space::MD))
                .pb(px(space::XS))
                .child(div().flex_1().min_w_0().child(start_line))
                .child(div().flex_shrink_0().child(copy_btn)),
        )
        .children(header_lines)
        .children(body_el)
        .into_any_element()
}

fn code_cell(id: String, text: &str, cx: &App) -> AnyElement {
    ui::selectable_mono(id, text.to_string(), cx)
        .overflow_hidden()
        .line_height(px(KV_LINE_HEIGHT))
        .into_any_element()
}

fn pair_rows(prefix: &str, pairs: &[Pair], cx: &App) -> Vec<Vec<AnyElement>> {
    let palette = ActiveStreamglassTheme::palette(cx);
    pairs
        .iter()
        .enumerate()
        .map(|(row, p)| {
            let key = ui::selectable_mono(format!("{prefix}-r{row}-c0"), p.name.clone(), cx)
                .overflow_hidden()
                .font_weight(FontWeight::MEDIUM)
                .line_height(px(KV_LINE_HEIGHT))
                .text_color(palette.text_secondary.to_hsla())
                .into_any_element();
            let val = if p.value.is_empty() {
                div()
                    .line_height(px(KV_LINE_HEIGHT))
                    .text_size(px(typography::CODE - 1.0))
                    .text_color(palette.muted.to_hsla())
                    .child("(empty)")
                    .into_any_element()
            } else {
                code_cell(format!("{prefix}-r{row}-c1"), &p.value, cx)
            };
            vec![key, val]
        })
        .collect()
}

/// `PairTable`: `Title (N)` heading plus a table; nothing when empty.
fn pair_table(
    title: &str,
    columns: &[&str],
    rows: Vec<Vec<AnyElement>>,
    palette: &StreamglassPalette,
) -> Option<AnyElement> {
    if rows.is_empty() {
        return None;
    }
    Some(
        div()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .child(ui::h3(format!("{title} ({})", rows.len()), palette))
            .child(ui::table(columns, rows, palette))
            .into_any_element(),
    )
}

fn dash(text: &str) -> String {
    if text.is_empty() {
        "—".into()
    } else {
        text.to_string()
    }
}

impl InspectorPanel {
    /// `ViewToggle` (Structured / Raw).
    fn view_toggle(&self, side: MessageSide, mode: BodyMode, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let button = |id: &'static str,
                      label: &'static str,
                      tip: &'static str,
                      target: BodyMode,
                      cx: &mut Context<Self>| {
            Button::new(id)
                .label(label)
                .ghost()
                .small()
                .rounded(ButtonRounded::None)
                .cursor_pointer()
                .selected(mode == target)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| {
                    match side {
                        MessageSide::Request => this.request_mode = target,
                        MessageSide::Response => this.response_mode = target,
                    }
                    cx.notify();
                }))
        };
        let (structured_id, raw_id) = match side {
            MessageSide::Request => ("req-structured", "req-raw"),
            MessageSide::Response => ("res-structured", "res-raw"),
        };
        div()
            .flex()
            .self_start()
            .mt(px(space::XXS))
            .border_1()
            .border_color(palette.line_strong.to_hsla())
            .rounded(px(radii::BUTTON))
            .bg(palette.panel.to_hsla())
            .overflow_hidden()
            .child(button(
                structured_id,
                "Structured",
                "Parsed key/value or preview view",
                BodyMode::Structured,
                cx,
            ))
            .child(div().w(px(1.0)).bg(palette.line.to_hsla()))
            .child(button(raw_id, "Raw", "Raw body text", BodyMode::Raw, cx))
            .into_any_element()
    }

    /// Sticky two-column Key/Value table with aligned column dividers, wrapped monospace values,
    /// row hover feedback, per-row hover copy and a header Copy all action.
    #[allow(clippy::too_many_arguments)]
    fn kv_sticky_table<'a>(
        &self,
        scroll_id: &'static str,
        prefix: &'static str,
        scroll: &ScrollHandle,
        key_width: f32,
        columns: (&'static str, &'static str),
        entries: impl ExactSizeIterator<Item = (&'a str, &'a str)>,
        copy_all_text: String,
        copy_all_toast: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let row_count = entries.len();
        let hover_bg = palette.hover.to_hsla();
        let row_hover = palette.hover.opacity(0.55).to_hsla();
        let copy_all_btn = div()
            .id(SharedString::from(format!("{prefix}-copy-all")))
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(space::XS))
            .px(px(space::SM))
            .py(px(space::XXS))
            .rounded(px(radii::BADGE))
            .cursor_pointer()
            .text_size(px(typography::INSPECTOR_PILL))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.muted.to_hsla())
            .hover(move |s| s.bg(hover_bg).text_color(palette.text.to_hsla()))
            .tooltip(|window, cx| Tooltip::new("Copy all entries").build(window, cx))
            .child(ui::icon(IconName::Copy, metrics::ICON_SM, palette.muted))
            .child("Copy all")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_all_text.clone()));
                this.toast(copy_all_toast.into(), cx);
            }));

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
            .child(
                div()
                    .w(px(key_width))
                    .flex_shrink_0()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .px(px(space::LG))
                    .border_r_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .child(columns.0),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::MD))
                    .pl(px(space::LG))
                    .pr(px(space::MD))
                    .child(columns.1)
                    .child(copy_all_btn),
            );

        let rows: Vec<AnyElement> = entries
            .enumerate()
            .map(|(ri, (name, value))| {
                let val_el: AnyElement = if value.is_empty() {
                    div()
                        .flex_1()
                        .min_w_0()
                        .line_height(px(KV_LINE_HEIGHT))
                        .text_size(px(typography::CODE - 1.0))
                        .text_color(palette.muted.to_hsla())
                        .child("(empty)")
                        .into_any_element()
                } else {
                    ui::selectable_mono(format!("{prefix}-r{ri}-c1"), value.to_string(), cx)
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .line_height(px(KV_LINE_HEIGHT))
                        .text_color(palette.text.to_hsla())
                        .into_any_element()
                };
                let copy_btn = (!value.is_empty()).then(|| {
                    ui::hover_copy_button(
                        format!("{prefix}-r{ri}-copy"),
                        value.to_string(),
                        format!("Copied {name} value"),
                        KV_ROW_GROUP,
                        &palette,
                    )
                });
                div()
                    .group(KV_ROW_GROUP)
                    .flex()
                    .items_stretch()
                    .when(ri % 2 == 1, |d| {
                        d.bg(palette.raised.opacity(0.28).to_hsla())
                    })
                    .hover(move |s| s.bg(row_hover))
                    .when(ri + 1 < row_count, |d| {
                        d.border_b_1().border_color(palette.line_subtle.to_hsla())
                    })
                    .child(
                        div()
                            .w(px(key_width))
                            .flex_shrink_0()
                            .min_w_0()
                            .overflow_hidden()
                            .px(px(space::LG))
                            .py(px(space::SM))
                            .border_r_1()
                            .border_color(palette.line_subtle.to_hsla())
                            .child(
                                ui::selectable_mono(
                                    format!("{prefix}-r{ri}-c0"),
                                    name.to_string(),
                                    cx,
                                )
                                .overflow_hidden()
                                .font_weight(FontWeight::MEDIUM)
                                .line_height(px(KV_LINE_HEIGHT))
                                .text_color(palette.text_secondary.to_hsla()),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_start()
                            .pl(px(space::LG))
                            .pr(px(space::MD))
                            .py(px(space::SM))
                            .child(val_el)
                            .children(copy_btn),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .flex_1()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(palette.panel.to_hsla())
            .child(header)
            .child(
                div()
                    .id(scroll_id)
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(scroll)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .pb(px(space::MD))
                            .children(rows),
                    ),
            )
            .into_any_element()
    }

    fn render_body_notice_banner(
        &self,
        side: MessageSide,
        message: &HttpMessage,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let load_state = match side {
            MessageSide::Request => &self.request_full_body,
            MessageSide::Response => &self.response_full_body,
        };
        let full_loaded = load_state.loaded_text.is_some();
        let notice = body_preview_notice(message, full_loaded)?;
        let can_load = message.has_stored_body() && !full_loaded;
        let loading = load_state.loading;
        let load_err = load_state.error.clone();
        let tone = if load_err.is_some() {
            palette.danger
        } else if message.has_stored_body() {
            palette.accent
        } else {
            palette.q_warn
        };
        let glyph = if load_err.is_some() {
            IconName::CircleAlert
        } else if message.has_stored_body() {
            IconName::HardDrive
        } else {
            IconName::TriangleAlert
        };
        let (banner_id, button_id, body_side) = match side {
            MessageSide::Request => (
                "req-body-preview-notice",
                "req-load-full-body",
                BodySide::Request,
            ),
            MessageSide::Response => (
                "res-body-preview-notice",
                "res-load-full-body",
                BodySide::Response,
            ),
        };
        let display_text = match load_err {
            Some(err) => format!("{notice} Load error: {err}"),
            None => notice,
        };
        let button_label = if loading {
            "Loading full body".to_string()
        } else {
            load_full_body_label(message)
        };
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(space::SM))
                .px(px(space::MD))
                .py(px(space::SM))
                .border_b_1()
                .border_color(tone.mix(palette.line, 35.0).to_hsla())
                .bg(tone.mix(palette.bg, 8.0).to_hsla())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .gap(px(space::SM))
                        .child(div().pt(px(1.0)).child(ui::icon(glyph, 12.0, tone)))
                        .child(
                            ui::selectable_text(banner_id, display_text)
                                .flex_1()
                                .min_w_0()
                                .text_size(px(11.0))
                                .line_height(px(15.0))
                                .text_color(tone.to_hsla()),
                        ),
                )
                .when(can_load, |d| {
                    d.child(
                        Button::new(button_id)
                            .xsmall()
                            .disabled(loading)
                            .label(button_label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.load_full_body_for_side(body_side, window, cx);
                            })),
                    )
                })
                .into_any_element(),
        )
    }

    fn raw_body(&self, side: MessageSide, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let (hydrated, viewer, pending_id, msg_opt) = match side {
            MessageSide::Request => (
                self.hydrated_request,
                &self.request_body,
                "req-body-pending",
                self.record.as_ref().and_then(|r| r.request.as_ref()),
            ),
            MessageSide::Response => (
                self.hydrated_response,
                &self.response_body,
                "res-body-pending",
                self.record.as_ref().and_then(|r| r.response.as_ref()),
            ),
        };
        let notice = msg_opt.and_then(|m| self.render_body_notice_banner(side, m, cx));
        let body: AnyElement = if self.record.is_some() && hydrated {
            viewer.clone().into_any_element()
        } else {
            let label = if self.record.is_none() && self.load_error.is_some() {
                "Unavailable"
            } else if self.record.is_none() {
                "Loading"
            } else {
                "No body"
            };
            ui::selectable_muted(pending_id, label, &palette).into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .child(ui::h3("Body", &palette))
            .children(notice)
            .child(body)
            .into_any_element()
    }

    /// Cookies sit below the body as a collapsed disclosure in both views.
    fn cookies_disclosure(&self, cookies: &[Pair], cx: &mut Context<Self>) -> Option<AnyElement> {
        if cookies.is_empty() {
            return None;
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let key = "request-cookies";
        let open = self.is_open(key, false);
        let header = ui::disclosure_header(
            "disclosure-request-cookies",
            format!("Cookies ({})", cookies.len()),
            open,
            &palette,
            cx.listener(move |this, _, _, cx| this.toggle(key.into(), false, cx)),
        );
        let table = open.then(|| {
            ui::table(
                &["Name", "Value"],
                pair_rows("req-cookies", cookies, cx),
                &palette,
            )
            .pl(px(space::XL))
        });
        Some(
            div()
                .flex()
                .flex_col()
                .child(header)
                .children(table)
                .into_any_element(),
        )
    }

    fn multipart_section(
        &self,
        structure: &RequestStructure,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if structure.parts.is_empty() {
            return None;
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let rows: Vec<Vec<AnyElement>> = structure
            .parts
            .iter()
            .enumerate()
            .map(|(row, p)| {
                vec![
                    code_cell(format!("req-mp-r{row}-c0"), &p.name, cx),
                    code_cell(format!("req-mp-r{row}-c1"), &dash(&p.filename), cx),
                    code_cell(format!("req-mp-r{row}-c2"), &dash(&p.content_type), cx),
                    ui::selectable_text(
                        format!("req-mp-r{row}-c3"),
                        format_size(Some(p.size as f64)),
                    )
                    .into_any_element(),
                ]
            })
            .collect();
        let previews: Vec<AnyElement> = structure
            .parts
            .iter()
            .enumerate()
            .filter_map(|(index, part)| {
                let text = part.text.as_deref().filter(|t| !t.is_empty())?;
                let key: SharedString = format!("part-{index}").into();
                let open = self.is_open(&key, false);
                let label = format!(
                    "{}{}",
                    if part.name.is_empty() {
                        format!("Part {}", index + 1)
                    } else {
                        part.name.clone()
                    },
                    if part.truncated { " (truncated)" } else { "" }
                );
                let toggle_key = key.clone();
                let header = ui::disclosure_header(
                    SharedString::from(format!("disclosure-{key}")),
                    label,
                    open,
                    &palette,
                    cx.listener(move |this, _, _, cx| this.toggle(toggle_key.clone(), false, cx)),
                );
                let body = open.then(|| {
                    ui::selectable_mono(format!("req-mp-preview-{index}"), text.to_string(), cx)
                        .overflow_hidden()
                        .line_height(px(KV_LINE_HEIGHT))
                        .p(px(space::MD))
                        .rounded(px(radii::CARD))
                        .border_1()
                        .border_color(palette.line.to_hsla())
                        .bg(palette.raised.to_hsla())
                });
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(space::XS))
                        .child(header)
                        .children(body)
                        .into_any_element(),
                )
            })
            .collect();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(space::XS))
                .child(ui::h3(
                    format!("Multipart parts ({})", structure.parts.len()),
                    &palette,
                ))
                .child(ui::table(
                    &["Name", "Filename", "Type", "Size"],
                    rows,
                    &palette,
                ))
                .children(previews)
                .into_any_element(),
        )
    }

    /// Set-Cookie headers sit below the response body as a collapsed disclosure.
    fn set_cookies_disclosure(
        &self,
        cookies: &[SetCookie],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if cookies.is_empty() {
            return None;
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let key = "response-set-cookie";
        let open = self.is_open(key, false);
        let header = ui::disclosure_header(
            "disclosure-response-set-cookie",
            format!("Set-Cookie ({})", cookies.len()),
            open,
            &palette,
            cx.listener(move |this, _, _, cx| this.toggle(key.into(), false, cx)),
        );
        let table = open.then(|| {
            let rows: Vec<Vec<AnyElement>> = cookies
                .iter()
                .enumerate()
                .map(|(row, c)| {
                    let flags = if c.flags.is_empty() {
                        "—".to_string()
                    } else {
                        c.flags.join(", ")
                    };
                    vec![
                        code_cell(format!("res-sc-r{row}-c0"), &c.name, cx),
                        code_cell(format!("res-sc-r{row}-c1"), &c.value, cx),
                        ui::selectable_text(format!("res-sc-r{row}-c2"), dash(&c.domain))
                            .into_any_element(),
                        ui::selectable_text(format!("res-sc-r{row}-c3"), dash(&c.path))
                            .into_any_element(),
                        ui::selectable_text(format!("res-sc-r{row}-c4"), dash(&c.expires))
                            .into_any_element(),
                        ui::selectable_text(format!("res-sc-r{row}-c5"), flags).into_any_element(),
                    ]
                })
                .collect();
            ui::table(
                &["Name", "Value", "Domain", "Path", "Expires", "Flags"],
                rows,
                &palette,
            )
            .pl(px(space::XL))
        });
        Some(
            div()
                .flex()
                .flex_col()
                .child(header)
                .children(table)
                .into_any_element(),
        )
    }

    pub(crate) fn cached_request_structure<'a>(
        &'a self,
        record: &CaptureRecord,
    ) -> Option<Cow<'a, RequestStructure>> {
        let request = record.request.as_ref()?;
        Some(
            match self
                .request_structure
                .as_ref()
                .filter(|(id, _)| *id == record.id)
            {
                Some((_, cached)) => Cow::Borrowed(cached),
                None => Cow::Owned(http_structure::request_structure(request, &record.url)),
            },
        )
    }

    /// Proxyman-style Request -> Headers tab: sticky Key/Value table grid.
    pub(crate) fn render_request_headers(
        &self,
        record: &CaptureRecord,
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let headers = record
            .request
            .as_ref()
            .map_or(&[][..], |r| r.headers.as_slice());
        if headers.is_empty() {
            return empty_pane(IconName::ListFilter, "No Request Headers", None, &palette);
        }
        let copy_all = headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        self.kv_sticky_table(
            "req-hdr-scroll",
            "req-hdr",
            scroll,
            ui::kv_key_col_width(self.request_pane_width()),
            ("Key", "Value"),
            headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            copy_all,
            "Copied request headers",
            cx,
        )
    }

    /// Proxyman-style Request -> Query tab: sticky URL query parameter grid.
    pub(crate) fn render_request_query(
        &self,
        record: &CaptureRecord,
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let query = self
            .cached_request_structure(record)
            .map(|s| s.query.clone())
            .unwrap_or_else(|| http_structure::parse_query(&record.url));
        if query.is_empty() {
            return empty_pane(
                IconName::Search,
                "No Query Parameters",
                Some("This request URL has no query string."),
                &palette,
            );
        }
        let copy_all = query
            .iter()
            .map(|p| format!("{}={}", p.name, p.value))
            .collect::<Vec<_>>()
            .join("\n");
        self.kv_sticky_table(
            "req-query-scroll",
            "req-query-tab",
            scroll,
            ui::kv_key_col_width(self.request_pane_width()),
            ("Key", "Value"),
            query.iter().map(|p| (p.name.as_str(), p.value.as_str())),
            copy_all,
            "Copied query parameters",
            cx,
        )
    }

    /// Proxyman-style Request -> Cookies tab: sticky parsed Cookie header table.
    pub(crate) fn render_request_cookies(
        &self,
        record: &CaptureRecord,
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let cookies = self
            .cached_request_structure(record)
            .map(|s| s.cookies.clone())
            .unwrap_or_default();
        if cookies.is_empty() {
            return empty_pane(IconName::Tags, "No Cookies", None, &palette);
        }
        let copy_all = cookies
            .iter()
            .map(|p| format!("{}={}", p.name, p.value))
            .collect::<Vec<_>>()
            .join("; ");
        self.kv_sticky_table(
            "req-cookies-scroll",
            "req-cookies-tab",
            scroll,
            ui::kv_key_col_width(self.request_pane_width()),
            ("Name", "Value"),
            cookies.iter().map(|p| (p.name.as_str(), p.value.as_str())),
            copy_all,
            "Copied request cookies",
            cx,
        )
    }

    /// Proxyman-style Request -> Body tab: flush full-pane body viewer, Form/Multipart
    /// structured view when present, or centered `Empty Body`.
    pub(crate) fn render_request_body(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let custom_fields = self.render_custom_fields(InspectorTab::Request, cx);
        let Some(request) = record.request.as_ref() else {
            if self.record.is_none() && self.load_error.is_none() && !self.loading_slow {
                return div().flex_1().size_full().into_any_element();
            }
            let (glyph, label) = if self.record.is_none() && self.load_error.is_some() {
                (IconName::CircleAlert, "Unavailable")
            } else if self.record.is_none() {
                (IconName::Clock, "Loading")
            } else {
                (IconName::Braces, "Empty Body")
            };
            return empty_pane(glyph, label, None, &palette);
        };
        let structure = self
            .cached_request_structure(record)
            .unwrap_or_else(|| Cow::Owned(http_structure::request_structure(request, &record.url)));
        let has_form_or_mp = !structure.form.is_empty() || !structure.parts.is_empty();
        if has_form_or_mp {
            let mut children: Vec<AnyElement> =
                vec![self.view_toggle(MessageSide::Request, self.request_mode, cx)];
            match self.request_mode {
                BodyMode::Raw => {
                    if self.record.is_some() && self.hydrated_request {
                        children.push(
                            div()
                                .min_h(px(200.0))
                                .flex()
                                .flex_col()
                                .rounded(px(radii::CARD))
                                .border_1()
                                .border_color(palette.line.to_hsla())
                                .overflow_hidden()
                                .child(self.request_body.clone())
                                .into_any_element(),
                        );
                    } else if self.loading_slow || self.record.is_some() {
                        children.push(empty_pane(IconName::Clock, "Loading", None, &palette));
                    }
                }
                BodyMode::Structured => {
                    children.extend(pair_table(
                        "Form",
                        &["Key", "Value"],
                        pair_rows("req-form", &structure.form, cx),
                        &palette,
                    ));
                    children.extend(self.multipart_section(&structure, cx));
                }
            }
            children.extend(custom_fields);
            return div()
                .flex()
                .flex_col()
                .gap(px(space::MD))
                .p(px(space::LG))
                .children(children)
                .into_any_element();
        }
        let unavailable = request.body_unavailable.unwrap_or(false);
        let has_preview = request
            .body_preview
            .as_deref()
            .is_some_and(|p| !p.is_empty());
        let has_stored = request.has_stored_body();
        if request.body.is_empty() && !unavailable && !has_stored && !has_preview {
            if let Some(cf) = custom_fields {
                return div()
                    .flex_1()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(empty_pane(IconName::Braces, "Empty Body", None, &palette))
                    .child(div().p(px(space::LG)).child(cf))
                    .into_any_element();
            }
            return empty_pane(IconName::Braces, "Empty Body", None, &palette);
        }
        let notice = self.render_body_notice_banner(MessageSide::Request, request, cx);
        if self.record.is_some() && self.hydrated_request {
            if let Some(cf) = custom_fields {
                return div()
                    .flex_1()
                    .size_full()
                    .flex()
                    .flex_col()
                    .children(notice)
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(160.0))
                            .flex()
                            .flex_col()
                            .child(self.request_body.clone()),
                    )
                    .child(
                        div()
                            .p(px(space::LG))
                            .border_t_1()
                            .border_color(palette.line.to_hsla())
                            .child(cf),
                    )
                    .into_any_element();
            }
            return div()
                .flex_1()
                .size_full()
                .min_h_0()
                .flex()
                .flex_col()
                .children(notice)
                .child(self.request_body.clone())
                .into_any_element();
        }
        if !self.loading_slow {
            return div().flex_1().size_full().into_any_element();
        }
        empty_pane(IconName::Clock, "Loading", None, &palette)
    }

    /// Proxyman-style Request -> Raw tab: syntax-colored HTTP wire view (method/target/proto,
    /// green header names, warm header values, crisp monospace body).
    pub(crate) fn render_request_raw(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let Some(request) = record.request.as_ref() else {
            if self.record.is_none() && self.load_error.is_none() && !self.loading_slow {
                return div().flex_1().size_full().into_any_element();
            }
            let (glyph, label) = if self.record.is_none() && self.load_error.is_some() {
                (IconName::CircleAlert, "Unavailable")
            } else if self.record.is_none() {
                (IconName::Clock, "Loading")
            } else {
                (IconName::CodeXml, "No Request Data")
            };
            return empty_pane(glyph, label, None, &palette);
        };
        let mono = ui::mono_font(cx);
        let proto = http_version_label(record);
        let target = raw_request_target(&record.url);
        let method_color = palette.method_color(&record.method).to_hsla();
        let start_line = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap(px(space::SM))
            .font_family(mono.clone())
            .text_size(px(typography::CODE - 0.5))
            .line_height(px(RAW_LINE_HEIGHT))
            .child(
                ui::selectable_text("req-raw-method", record.method.clone())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(method_color),
            )
            .child(
                ui::selectable_text("req-raw-target", target.to_string())
                    .overflow_hidden()
                    .text_color(palette.text.to_hsla()),
            )
            .child(
                ui::selectable_text("req-raw-proto", proto.to_string())
                    .text_color(palette.muted.to_hsla()),
            )
            .into_any_element();
        let (req_raw_body, req_raw_unavailable) =
            raw_body_text(request, self.request_full_body.loaded_text.as_deref());
        let viewer =
            (self.record.is_some() && self.hydrated_request_raw).then_some(&self.request_raw_body);
        render_raw_http_view(
            "req-raw",
            start_line,
            &request.headers,
            req_raw_body,
            req_raw_unavailable,
            viewer,
            format_raw_request(record),
            cx,
        )
    }

    fn render_missing_response(
        &self,
        record: &CaptureRecord,
        complete_glyph: IconName,
        complete_label: &str,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.record.is_none() && self.load_error.is_none() && !self.loading_slow {
            return div().flex_1().size_full().into_any_element();
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let (glyph, label, detail) = missing_response_state(
            record,
            self.record.is_some(),
            self.load_error.as_deref(),
            complete_glyph,
            complete_label,
        );
        empty_pane(glyph, label, detail, &palette)
    }

    /// Proxyman-style Response -> Headers tab: sticky Key/Value table grid.
    pub(crate) fn render_response_headers(
        &self,
        record: &CaptureRecord,
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(response) = record.response.as_ref() else {
            return self.render_missing_response(
                record,
                IconName::ListFilter,
                "No Response Headers",
                cx,
            );
        };
        let palette = ActiveStreamglassTheme::palette(cx);
        let headers = response.headers.as_slice();
        if headers.is_empty() {
            return empty_pane(IconName::ListFilter, "No Response Headers", None, &palette);
        }
        let copy_all = headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n");
        self.kv_sticky_table(
            "res-hdr-scroll",
            "res-hdr",
            scroll,
            ui::kv_key_col_width(self.response_pane_width()),
            ("Key", "Value"),
            headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            copy_all,
            "Copied response headers",
            cx,
        )
    }

    /// Proxyman-style Response -> Set-Cookie tab: sticky 2-column `Key | Value` header with bold
    /// cookie `name | value` rows followed by indented attribute rows (`HttpOnly`, `SameSite`,
    /// `Partitioned`, `Secure`, `Path`, `Domain`, `Expires`).
    pub(crate) fn render_response_set_cookie(
        &self,
        record: &CaptureRecord,
        scroll: &ScrollHandle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(response) = record.response.as_ref() else {
            return self.render_missing_response(
                record,
                IconName::Tags,
                "No Set-Cookie Headers",
                cx,
            );
        };
        let palette = ActiveStreamglassTheme::palette(cx);
        let raw_values: Vec<String> =
            http_structure::header_values(&response.headers, "set-cookie")
                .into_iter()
                .map(str::to_string)
                .collect();
        let cookies = http_structure::parse_set_cookie(&raw_values);
        if cookies.is_empty() {
            return empty_pane(IconName::Tags, "No Set-Cookie Headers", None, &palette);
        }
        let key_w = ui::kv_key_col_width(self.response_pane_width());
        let copy_all_text = raw_values.join("\n");
        let hover_bg = palette.hover.to_hsla();
        let row_hover = palette.hover.opacity(0.55).to_hsla();
        let copy_all_btn = div()
            .id("res-sc-copy-all")
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(space::XS))
            .px(px(space::SM))
            .py(px(space::XXS))
            .rounded(px(radii::BADGE))
            .cursor_pointer()
            .text_size(px(typography::INSPECTOR_PILL))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.muted.to_hsla())
            .hover(move |s| s.bg(hover_bg).text_color(palette.text.to_hsla()))
            .tooltip(|window, cx| Tooltip::new("Copy all Set-Cookie headers").build(window, cx))
            .child(ui::icon(IconName::Copy, metrics::ICON_SM, palette.muted))
            .child("Copy all")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_all_text.clone()));
                this.toast("Copied Set-Cookie headers".into(), cx);
            }));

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
            .child(
                div()
                    .w(px(key_w))
                    .flex_shrink_0()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .px(px(space::LG))
                    .border_r_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .child("Key"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::MD))
                    .pl(px(space::LG))
                    .pr(px(space::MD))
                    .child("Value")
                    .child(copy_all_btn),
            );

        let cookie_count = cookies.len();
        let mut groups: Vec<AnyElement> = Vec::with_capacity(cookie_count);
        for (ci, cookie) in cookies.iter().enumerate() {
            let attrs = set_cookie_attribute_rows(cookie);
            let val_el: AnyElement = if cookie.value.is_empty() {
                div()
                    .flex_1()
                    .min_w_0()
                    .line_height(px(KV_LINE_HEIGHT))
                    .text_size(px(typography::CODE - 1.0))
                    .text_color(palette.muted.to_hsla())
                    .child("(empty)")
                    .into_any_element()
            } else {
                ui::selectable_mono(format!("res-sc-{ci}-val"), cookie.value.clone(), cx)
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .font_weight(FontWeight::SEMIBOLD)
                    .line_height(px(KV_LINE_HEIGHT))
                    .text_color(palette.text.to_hsla())
                    .into_any_element()
            };
            let parent_copy = (!cookie.value.is_empty()).then(|| {
                ui::hover_copy_button(
                    format!("res-sc-{ci}-copy"),
                    cookie.value.clone(),
                    format!("Copied {} value", cookie.name),
                    KV_ROW_GROUP,
                    &palette,
                )
            });
            let parent_row = div()
                .group(KV_ROW_GROUP)
                .flex()
                .items_stretch()
                .bg(palette.raised.opacity(0.28).to_hsla())
                .hover(move |s| s.bg(row_hover))
                .child(
                    div()
                        .w(px(key_w))
                        .flex_shrink_0()
                        .min_w_0()
                        .overflow_hidden()
                        .px(px(space::LG))
                        .py(px(space::SM))
                        .border_r_1()
                        .border_color(palette.line_subtle.to_hsla())
                        .child(
                            ui::selectable_mono(
                                format!("res-sc-{ci}-name"),
                                cookie.name.clone(),
                                cx,
                            )
                            .overflow_hidden()
                            .font_weight(FontWeight::BOLD)
                            .line_height(px(KV_LINE_HEIGHT))
                            .text_color(palette.text.to_hsla()),
                        ),
                )
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_start()
                        .pl(px(space::LG))
                        .pr(px(space::MD))
                        .py(px(space::SM))
                        .child(val_el)
                        .children(parent_copy),
                );
            let mut attr_rows: Vec<AnyElement> = Vec::with_capacity(attrs.len());
            for (ai, (k, v)) in attrs.into_iter().enumerate() {
                let is_security_flag =
                    matches!(k, "HttpOnly" | "Secure" | "Partitioned") && v == "True";
                let attr_copy = ui::hover_copy_button(
                    format!("res-sc-{ci}-acopy-{ai}"),
                    v.clone(),
                    format!("Copied {k} value"),
                    KV_ROW_GROUP,
                    &palette,
                );
                attr_rows.push(
                    div()
                        .group(KV_ROW_GROUP)
                        .flex()
                        .items_stretch()
                        .hover(move |s| s.bg(row_hover))
                        .child(
                            div()
                                .w(px(key_w))
                                .flex_shrink_0()
                                .min_w_0()
                                .overflow_hidden()
                                .pl(px(space::XXXL))
                                .pr(px(space::LG))
                                .py(px(space::XS))
                                .border_r_1()
                                .border_color(palette.line_subtle.to_hsla())
                                .child(
                                    ui::selectable_text(format!("res-sc-{ci}-ak-{ai}"), k)
                                        .line_height(px(KV_LINE_HEIGHT))
                                        .text_color(palette.text_secondary.to_hsla()),
                                ),
                        )
                        .child(
                            div()
                                .relative()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .items_start()
                                .pl(px(space::LG))
                                .pr(px(space::MD))
                                .py(px(space::XS))
                                .child(
                                    ui::selectable_text(format!("res-sc-{ci}-av-{ai}"), v)
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .line_height(px(KV_LINE_HEIGHT))
                                        .when(is_security_flag, |t| {
                                            t.font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.q_ok.to_hsla())
                                        })
                                        .when(!is_security_flag, |t| {
                                            t.text_color(palette.text.to_hsla())
                                        }),
                                )
                                .child(attr_copy),
                        )
                        .into_any_element(),
                );
            }
            groups.push(
                div()
                    .flex()
                    .flex_col()
                    .pb(px(space::XS))
                    .when(ci + 1 < cookie_count, |d| {
                        d.border_b_1().border_color(palette.line.to_hsla())
                    })
                    .child(parent_row)
                    .children(attr_rows)
                    .into_any_element(),
            );
        }

        div()
            .flex_1()
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(palette.panel.to_hsla())
            .child(header)
            .child(
                div()
                    .id("res-set-cookie-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .restrict_scroll_to_axis()
                    .track_scroll(scroll)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .w_full()
                            .pb(px(space::MD))
                            .children(groups),
                    ),
            )
            .into_any_element()
    }

    /// Proxyman-style Response -> Body tab: flush full-pane body viewer, image preview toggle,
    /// optional decoded output, or centered `Empty Body`.
    pub(crate) fn render_response_body(
        &mut self,
        record: &CaptureRecord,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(response) = record.response.as_ref() else {
            return self.render_missing_response(record, IconName::Braces, "Empty Body", cx);
        };
        let palette = ActiveStreamglassTheme::palette(cx);
        let custom_fields = self.render_custom_fields(InspectorTab::Response, cx);
        let has_image = self.image.as_ref().is_some_and(|i| i.preview.is_some());
        let decode_busy = self.decode.busy;
        let decode_record_id = record.id.clone();
        let decode_toolbar = div()
            .flex_none()
            .h(px(30.0))
            .px(px(space::LG))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(space::SM))
            .border_b_1()
            .border_color(palette.line_subtle.to_hsla())
            .bg(palette.raised.opacity(0.25).to_hsla())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .when(has_image, |d| {
                        d.child(self.view_toggle(MessageSide::Response, self.response_mode, cx))
                    }),
            )
            .child(
                Button::new("decode-response")
                    .label("Decode response")
                    .icon(IconName::KeyRound)
                    .ghost()
                    .xsmall()
                    .loading(decode_busy)
                    .disabled(decode_busy)
                    .tooltip("Decode response body with configured codecs (read-only)")
                    .when(!decode_busy, |b| b.cursor_pointer())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.decode_response(decode_record_id.clone(), true, window, cx)
                    })),
            );
        let decoded_panel =
            (self.decode.shown || self.decode.error.is_some()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .p(px(space::LG))
                    .border_t_1()
                    .border_color(palette.line.to_hsla())
                    .children(self.decode.error.clone().map(|e| {
                        decode_callout(
                            "res-decode-error",
                            IconName::CircleAlert,
                            palette.danger,
                            e,
                            &palette,
                        )
                    }))
                    .children(self.decode.shown.then(|| {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(space::SM))
                            .children(self.decode.warning.clone().filter(|w| !w.is_empty()).map(
                                |w| {
                                    decode_callout(
                                        "res-decode-warn",
                                        IconName::TriangleAlert,
                                        palette.q_warn,
                                        w,
                                        &palette,
                                    )
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(typography::H3))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_secondary.to_hsla())
                                    .child("DECODED BODY"),
                            )
                            .child(self.decoded_body.clone())
                    }))
            });

        if has_image {
            let mut children: Vec<AnyElement> = Vec::new();
            match self.response_mode {
                BodyMode::Raw => {
                    if self.record.is_some() && self.hydrated_response {
                        children.push(
                            div()
                                .min_h(px(200.0))
                                .flex()
                                .flex_col()
                                .rounded(px(radii::CARD))
                                .border_1()
                                .border_color(palette.line.to_hsla())
                                .overflow_hidden()
                                .child(self.response_body.clone())
                                .into_any_element(),
                        );
                    } else if self.loading_slow || self.record.is_some() {
                        children.push(empty_pane(IconName::Clock, "Loading", None, &palette));
                    }
                }
                BodyMode::Structured => {
                    children.extend(self.image_section(cx));
                }
            }
            children.extend(decoded_panel.map(IntoElement::into_any_element));
            children.extend(custom_fields);
            return div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(decode_toolbar)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(space::MD))
                        .p(px(space::LG))
                        .children(children),
                )
                .into_any_element();
        }
        let unavailable = response.body_unavailable.unwrap_or(false);
        let has_preview = response
            .body_preview
            .as_deref()
            .is_some_and(|p| !p.is_empty());
        let has_stored = response.has_stored_body();
        if response.body.is_empty() && !unavailable && !has_stored && !has_preview {
            return div()
                .flex_1()
                .size_full()
                .flex()
                .flex_col()
                .child(decode_toolbar)
                .child(empty_pane(IconName::Braces, "Empty Body", None, &palette))
                .children(decoded_panel)
                .children(custom_fields.map(|cf| div().p(px(space::LG)).child(cf)))
                .into_any_element();
        }
        let notice = self.render_body_notice_banner(MessageSide::Response, response, cx);
        if self.record.is_some() && self.hydrated_response {
            if decoded_panel.is_none() && custom_fields.is_none() {
                return div()
                    .flex_1()
                    .size_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(decode_toolbar)
                    .children(notice)
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(self.response_body.clone()),
                    )
                    .into_any_element();
            }
            return div()
                .flex_1()
                .size_full()
                .min_h_0()
                .flex()
                .flex_col()
                .child(decode_toolbar)
                .children(notice)
                .child(
                    div()
                        .flex_1()
                        .min_h(px(160.0))
                        .flex()
                        .flex_col()
                        .child(self.response_body.clone()),
                )
                .children(decoded_panel)
                .children(custom_fields.map(|cf| {
                    div()
                        .p(px(space::LG))
                        .border_t_1()
                        .border_color(palette.line.to_hsla())
                        .child(cf)
                }))
                .into_any_element();
        }
        if !self.loading_slow {
            return div()
                .flex_1()
                .size_full()
                .flex()
                .flex_col()
                .child(decode_toolbar)
                .into_any_element();
        }
        div()
            .flex_1()
            .size_full()
            .flex()
            .flex_col()
            .child(decode_toolbar)
            .child(empty_pane(IconName::Clock, "Loading", None, &palette))
            .into_any_element()
    }

    /// Proxyman-style Response -> Raw tab: syntax-colored HTTP wire view (HTTP/1.1 + colored
    /// status, green header names, warm header values, crisp monospace body).
    pub(crate) fn render_response_raw(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(response) = record.response.as_ref() else {
            return self.render_missing_response(record, IconName::CodeXml, "No Response Data", cx);
        };
        let palette = ActiveStreamglassTheme::palette(cx);
        let mono = ui::mono_font(cx);
        let proto = http_version_label(record);
        let status = response.status_code.or(record.status_code);
        let status_text = status
            .map(ui::format_status_with_reason)
            .unwrap_or_default();
        let status_color = match status {
            Some(200..=299) => palette.q_ok,
            Some(300..=399) => palette.accent,
            Some(400..=499) => palette.q_warn,
            Some(500..=599) => palette.danger,
            _ => palette.muted,
        }
        .to_hsla();
        let start_line = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap(px(space::SM))
            .font_family(mono.clone())
            .text_size(px(typography::CODE - 0.5))
            .line_height(px(RAW_LINE_HEIGHT))
            .child(
                ui::selectable_text("res-raw-proto", proto.to_string())
                    .text_color(palette.text.to_hsla()),
            )
            .when(!status_text.is_empty(), |d| {
                d.child(
                    ui::selectable_text("res-raw-status", status_text)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(status_color),
                )
            })
            .into_any_element();
        let (resp_raw_body, resp_raw_unavailable) =
            raw_body_text(response, self.response_full_body.loaded_text.as_deref());
        let viewer = (self.record.is_some() && self.hydrated_response_raw)
            .then_some(&self.response_raw_body);
        render_raw_http_view(
            "res-raw",
            start_line,
            &response.headers,
            resp_raw_body,
            resp_raw_unavailable,
            viewer,
            format_raw_response(record),
            cx,
        )
    }

    pub(crate) fn render_request(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut children: Vec<AnyElement> = Vec::new();
        let Some(request) = record.request.as_ref() else {
            children.push(self.raw_body(MessageSide::Request, cx));
            children.push(self.render_headers("request-headers", "Headers", &[], cx));
            children.extend(self.render_custom_fields(InspectorTab::Request, cx));
            return div()
                .flex()
                .flex_col()
                .gap(px(space::XS))
                .children(children)
                .into_any_element();
        };
        let structure: Cow<'_, RequestStructure> = match self
            .request_structure
            .as_ref()
            .filter(|(id, _)| *id == record.id)
        {
            Some((_, cached)) => Cow::Borrowed(cached),
            None => Cow::Owned(http_structure::request_structure(request, &record.url)),
        };
        if !structure.has_structure() {
            children.push(self.raw_body(MessageSide::Request, cx));
        } else {
            children.push(self.view_toggle(MessageSide::Request, self.request_mode, cx));
            match self.request_mode {
                BodyMode::Raw => children.push(self.raw_body(MessageSide::Request, cx)),
                BodyMode::Structured => {
                    children.extend(pair_table(
                        "Form",
                        &["Name", "Value"],
                        pair_rows("req-form", &structure.form, cx),
                        &palette,
                    ));
                    children.extend(self.multipart_section(&structure, cx));
                    if structure.form.is_empty() && structure.parts.is_empty() {
                        children.push(self.raw_body(MessageSide::Request, cx));
                    }
                    children.extend(pair_table(
                        "Query",
                        &["Name", "Value"],
                        pair_rows("req-query", &structure.query, cx),
                        &palette,
                    ));
                }
            }
        }
        children.extend(self.cookies_disclosure(&structure.cookies, cx));
        children.push(self.render_headers("request-headers", "Headers", &request.headers, cx));
        children.extend(self.render_custom_fields(InspectorTab::Request, cx));
        div()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .children(children)
            .into_any_element()
    }

    fn image_section(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let (preview, image) = self.image.as_ref()?.preview.as_ref()?;
        let (width, height) = match preview.dimensions {
            Some((w, h)) => {
                let scale = (IMAGE_MAX / w.max(h) as f32).min(1.0);
                (w as f32 * scale, h as f32 * scale)
            }
            None => (IMAGE_MAX, IMAGE_MAX),
        };
        let meta = match preview.dimensions {
            Some((w, h)) => format!(
                "{w} × {h} · {}",
                format_size(Some(preview.bytes.len() as f64))
            ),
            None => format_size(Some(preview.bytes.len() as f64)),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(ui::h3("Image", &palette))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .p(px(space::LG))
                        .rounded(px(radii::CARD))
                        .border_1()
                        .border_color(palette.line.to_hsla())
                        .bg(palette.bg.to_hsla())
                        .child(
                            img(image.clone())
                                .w(px(width))
                                .h(px(height))
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .px(px(space::SM))
                                .py(px(space::XXS))
                                .rounded(px(radii::BADGE))
                                .border_1()
                                .border_color(palette.line.to_hsla())
                                .bg(palette.raised.to_hsla())
                                .font_family(ui::mono_font(cx))
                                .text_size(px(10.5))
                                .text_color(palette.text_secondary.to_hsla())
                                .child(preview.mime),
                        )
                        .child(
                            ui::selectable_muted("res-image-caption", meta, &palette)
                                .text_size(px(11.0)),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_response(
        &mut self,
        record: &CaptureRecord,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        let Some(response) = record.response.as_ref() else {
            children.push(self.raw_body(MessageSide::Response, cx));
            children.push(self.render_headers("response-headers", "Headers", &[], cx));
            children.extend(self.render_custom_fields(InspectorTab::Response, cx));
            return div()
                .flex()
                .flex_col()
                .gap(px(space::XS))
                .children(children)
                .into_any_element();
        };
        let cookies = http_structure::parse_set_cookie(&http_structure::header_values(
            &response.headers,
            "set-cookie",
        ));
        let has_image = self.image.as_ref().is_some_and(|i| i.preview.is_some());
        if !has_image {
            children.push(self.raw_body(MessageSide::Response, cx));
        } else {
            children.push(self.view_toggle(MessageSide::Response, self.response_mode, cx));
            match self.response_mode {
                BodyMode::Raw => children.push(self.raw_body(MessageSide::Response, cx)),
                BodyMode::Structured => {
                    children.extend(self.image_section(cx));
                }
            }
        }
        children.extend(self.set_cookies_disclosure(&cookies, cx));
        children.push(self.render_headers("response-headers", "Headers", &response.headers, cx));
        children.push(self.render_decoded(record, cx));
        children.extend(self.render_custom_fields(InspectorTab::Response, cx));
        div()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .children(children)
            .into_any_element()
    }

    /// `DecodedInspector`: "Decode response" plus the read-only decoded body.
    fn render_decoded(&self, record: &CaptureRecord, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let busy = self.decode.busy;
        let record_id = record.id.clone();
        let has_response = record.response.is_some();
        div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .pt(px(space::MD))
            .child(
                div().flex().child(
                    Button::new("decode-response")
                        .label("Decode response")
                        .icon(IconName::KeyRound)
                        .loading(busy)
                        .disabled(busy)
                        .when(!busy, |b| b.cursor_pointer())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.decode_response(record_id.clone(), has_response, window, cx)
                        })),
                ),
            )
            .children(self.decode.error.clone().map(|e| {
                decode_callout(
                    "res-decode-error",
                    IconName::CircleAlert,
                    palette.danger,
                    e,
                    &palette,
                )
            }))
            .children(self.decode.shown.then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .children(
                        self.decode
                            .warning
                            .clone()
                            .filter(|w| !w.is_empty())
                            .map(|w| {
                                decode_callout(
                                    "res-decode-warn",
                                    IconName::TriangleAlert,
                                    palette.q_warn,
                                    w,
                                    &palette,
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(typography::H3))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_secondary.to_hsla())
                            .child("DECODED BODY"),
                    )
                    .child(self.decoded_body.clone())
            }))
            .into_any_element()
    }

    /// Decode on the background executor via `bridge.decode_record`; a newer record generation
    /// discards stale results.
    fn decode_response(
        &mut self,
        record_id: String,
        has_response: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !has_response {
            return;
        }
        self.decode.generation += 1;
        let generation = self.decode.generation;
        self.decode.busy = true;
        self.decode.error = None;
        cx.notify();
        let bridge = crate::bridge(cx);
        let background = cx.background_executor().clone();
        self.decode._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = background
                .spawn(async move {
                    let raw = bridge
                        .decode_record(&record_id, None)
                        .map_err(|e| e.to_string())?;
                    bridge::parse_codec_decode(raw)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.decode.generation != generation {
                    return;
                }
                this.decode.busy = false;
                match result {
                    Ok(decoded) => {
                        this.decode.warning = Some(decoded.warning);
                        this.decode.shown = true;
                        this.decoded_body.update(cx, |v, cx| {
                            v.show_body(Some(&decoded.body), false, None, window, cx)
                        });
                    }
                    Err(error) => {
                        this.decode.error = Some(error);
                        this.decode.shown = false;
                    }
                }
                cx.notify();
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::{MockBridge, UiBackendBridge};
    use crate::inspector::overview;

    #[test]
    fn preview_notices_and_lazy_load_label_cover_spilled_and_unavailable() {
        let spilled = HttpMessage {
            headers: vec![("Content-Type".into(), "application/json".into())],
            status_code: Some(200),
            size: Some(40 * 1024 * 1024),
            encoded_size: Some(40 * 1024 * 1024),
            body_stored: Some(true),
            body_file: Some("flow-1.resp".into()),
            body_bytes: Some(40 * 1024 * 1024),
            body_preview: Some("{\"hello\":\"world\"".into()),
            body_preview_bytes: Some(64 * 1024),
            ..Default::default()
        };
        let before = body_preview_notice(&spilled, false).expect("notice before load");
        assert!(before.contains("stored on disk"));
        assert!(before.contains("Body editing via breakpoints/rules is unavailable"));
        let after = body_preview_notice(&spilled, true).expect("notice after load");
        assert!(after.contains("Loaded full body"));
        assert!(load_full_body_label(&spilled).starts_with("Load full body ("));

        let ov = overview::retention_notice("Response", &spilled).expect("overview notice");
        assert!(ov.contains("stored on disk"));
        assert!(ov.contains("Body tab"));

        let unavail_with_preview = HttpMessage {
            body_unavailable: Some(true),
            body_bytes: Some(12 * 1024 * 1024),
            body_preview: Some("partial preview".into()),
            body_preview_bytes: Some(64 * 1024),
            ..Default::default()
        };
        let unavail_notice =
            body_preview_notice(&unavail_with_preview, false).expect("unavailable preview notice");
        assert!(unavail_notice.contains("Truncated preview"));
        assert!(unavail_notice.contains("64"));
        let ov_unavail = overview::retention_notice("Response", &unavail_with_preview)
            .expect("overview unavail");
        assert!(ov_unavail.contains("truncated preview"));

        let unavail_empty = HttpMessage {
            body_unavailable: Some(true),
            ..Default::default()
        };
        assert!(body_preview_notice(&unavail_empty, false).is_none());
    }

    #[test]
    fn mock_bridge_lazy_loads_spilled_body_and_events() {
        let bridge = MockBridge::new(std::env::temp_dir());
        let rec = CaptureRecord {
            id: "rec-lazy".into(),
            kind: "request".into(),
            method: "GET".into(),
            url: "https://api.example.com/large".into(),
            state: "complete".into(),
            response: Some(HttpMessage {
                body_stored: Some(true),
                body_file: Some("rec-lazy.resp".into()),
                body_preview: Some("{\"preview\":true".into()),
                body_preview_bytes: Some(15),
                ..Default::default()
            }),
            ..Default::default()
        };
        bridge.insert_detail(rec);
        bridge.insert_full_body(
            "rec-lazy",
            BodySide::Response,
            b"{\"preview\":true,\"full\":42}".to_vec(),
        );
        let loaded = bridge
            .load_full_body("rec-lazy".into(), BodySide::Response)
            .expect("lazy load full body");
        assert_eq!(loaded, "{\"preview\":true,\"full\":42}");
    }

    #[test]
    fn raw_body_text_prefers_loaded_then_retained_then_preview() {
        let mut message = HttpMessage {
            body: "retained".into(),
            body_preview: Some("preview".into()),
            body_unavailable: Some(true),
            ..Default::default()
        };
        assert_eq!(raw_body_text(&message, Some("full")), (Some("full"), false));
        assert_eq!(raw_body_text(&message, None), (Some("retained"), false));
        message.body.clear();
        assert_eq!(raw_body_text(&message, None), (Some("preview"), false));
        message.body_preview = None;
        assert_eq!(raw_body_text(&message, None), (None, true));
    }

    #[test]
    fn missing_response_state_distinguishes_errors_and_pending() {
        let mut failed = CaptureRecord::default();
        failed.state = "error".to_string();
        failed.error = Some("Client disconnected".to_string());
        let (glyph, label, detail) =
            missing_response_state(&failed, true, None, IconName::Braces, "Empty Body");
        assert!(matches!(glyph, IconName::CircleAlert));
        assert_eq!(label, "Request failed");
        assert_eq!(detail, Some("Client disconnected"));

        let mut interrupted = CaptureRecord::default();
        interrupted.state = "interrupted".to_string();
        interrupted.interruption_reason = Some("SSL inspection enabled".to_string());
        let (_, label, detail) =
            missing_response_state(&interrupted, true, None, IconName::Braces, "Empty Body");
        assert_eq!(label, "Request interrupted");
        assert_eq!(detail, Some("SSL inspection enabled"));

        let mut pending = CaptureRecord::default();
        pending.state = "pending".to_string();
        let (_, label, detail) =
            missing_response_state(&pending, true, None, IconName::Braces, "Empty Body");
        assert_eq!(label, "Waiting for response");
        assert_eq!(detail, None);

        let mut complete = CaptureRecord::default();
        complete.state = "complete".to_string();
        let (_, label, detail) =
            missing_response_state(&complete, true, None, IconName::Braces, "Empty Body");
        assert_eq!(label, "Empty Body");
        assert_eq!(detail, None);
    }
}
