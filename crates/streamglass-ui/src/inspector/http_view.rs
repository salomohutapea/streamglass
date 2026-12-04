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
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, FontWeight, IntoElement, ObjectFit,
    ParentElement as _, SharedString, Styled as _, StyledImage as _, Window, div, img,
};
use streamglass_core::CaptureRecord;

use super::http_structure::{self, Pair, RequestStructure, SetCookie, format_size};
use super::{BodyMode, InspectorPanel, ui};
use crate::bridge;
use crate::state::InspectorTab;
use crate::theme::{ActiveStreamglassTheme, StreamglassPalette};

/// Longest side of the response image preview.
const IMAGE_MAX: f32 = 320.0;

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
        if req.body_unavailable.unwrap_or(false) {
            out.push_str("\n[Request body not retained; forwarded in full]");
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
    if resp.body_unavailable.unwrap_or(false) {
        out.push_str("\n[Response body not retained; forwarded in full]");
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

fn render_raw_http_view(
    id_prefix: &'static str,
    start_line: AnyElement,
    headers: &[(String, String)],
    body: Option<&str>,
    body_unavailable: bool,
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
            .child(
                ui::selectable_text(format!("{id_prefix}-hk-{i}"), format!("{name}: "))
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_size(px(crate::theme::typography::CODE - 0.5))
                    .text_color(key_color),
            )
            .child(
                ui::selectable_text(format!("{id_prefix}-hv-{i}"), value.clone())
                    .flex_1()
                    .min_w_0()
                    .font_family(mono.clone())
                    .text_size(px(crate::theme::typography::CODE - 0.5))
                    .text_color(val_color),
            )
            .into_any_element()
    });

    let body_el: Option<AnyElement> = if body_unavailable {
        Some(
            ui::selectable_muted(
                format!("{id_prefix}-body-unavail"),
                "[Body not retained; forwarded in full]",
                &palette,
            )
            .mt(px(10.0))
            .font_family(mono.clone())
            .text_size(px(crate::theme::typography::CODE - 0.5))
            .into_any_element(),
        )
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
            ui::selectable_text(format!("{id_prefix}-body"), display)
                .mt(px(10.0))
                .font_family(mono.clone())
                .text_size(px(crate::theme::typography::CODE - 0.5))
                .text_color(palette.text.to_hsla())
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

    div()
        .relative()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .px(px(12.0))
        .py(px(10.0))
        .pb(px(16.0))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(div().flex_1().min_w_0().child(start_line))
                .child(div().flex_shrink_0().child(copy_btn)),
        )
        .children(header_lines)
        .children(body_el)
        .into_any_element()
}

fn header_table_rows(prefix: &str, headers: &[(String, String)], cx: &App) -> Vec<Vec<AnyElement>> {
    headers
        .iter()
        .enumerate()
        .map(|(row, (name, value))| {
            vec![
                code_cell(format!("{prefix}-r{row}-c0"), name, cx),
                code_cell(format!("{prefix}-r{row}-c1"), value, cx),
            ]
        })
        .collect()
}

fn code_cell(id: String, text: &str, cx: &App) -> AnyElement {
    ui::selectable_mono(id, text.to_string(), cx).into_any_element()
}

fn pair_rows(prefix: &str, pairs: &[Pair], cx: &App) -> Vec<Vec<AnyElement>> {
    pairs
        .iter()
        .enumerate()
        .map(|(row, p)| {
            vec![
                code_cell(format!("{prefix}-r{row}-c0"), &p.name, cx),
                code_cell(format!("{prefix}-r{row}-c1"), &p.value, cx),
            ]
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
        let button =
            |id: &'static str, label: &'static str, target: BodyMode, cx: &mut Context<Self>| {
                Button::new(id)
                    .label(label)
                    .ghost()
                    .small()
                    .rounded(ButtonRounded::None)
                    .cursor_pointer()
                    .selected(mode == target)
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
            .mt(px(2.0))
            .border_1()
            .border_color(palette.line_strong.to_hsla())
            .rounded(px(5.0))
            .overflow_hidden()
            .child(button(
                structured_id,
                "Structured",
                BodyMode::Structured,
                cx,
            ))
            .child(button(raw_id, "Raw", BodyMode::Raw, cx))
            .into_any_element()
    }

    fn raw_body(&self, side: MessageSide, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let (hydrated, viewer, pending_id) = match side {
            MessageSide::Request => (
                self.hydrated_request,
                &self.request_body,
                "req-body-pending",
            ),
            MessageSide::Response => (
                self.hydrated_response,
                &self.response_body,
                "res-body-pending",
            ),
        };
        let body: AnyElement = if self.record.is_some() && hydrated {
            viewer.clone().into_any_element()
        } else {
            let label = if self.record.is_none() && self.load_error.is_some() {
                "Unavailable"
            } else if self.record.is_none() {
                "Loading…"
            } else {
                "No body"
            };
            ui::selectable_muted(pending_id, label, &palette).into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .child(ui::h3("Body", &palette))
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
            .pl(px(16.0))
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
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(palette.line.to_hsla())
                        .bg(palette.raised.to_hsla())
                });
                Some(
                    div()
                        .flex()
                        .flex_col()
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
                .gap(px(4.0))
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
            .pl(px(16.0))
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

    /// Proxyman-style Request -> Headers tab: full-pane table-bordered Key/Value grid.
    pub(crate) fn render_request_headers(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let headers = record
            .request
            .as_ref()
            .map_or(&[][..], |r| r.headers.as_slice());
        if headers.is_empty() {
            return ui::empty_pane_label("No Request Headers", &palette).into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .child(ui::table(
                &["Key", "Value"],
                header_table_rows("req-hdr", headers, cx),
                &palette,
            ))
            .into_any_element()
    }

    /// Proxyman-style Request -> Query tab: URL query parameter grid.
    pub(crate) fn render_request_query(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let query = self
            .cached_request_structure(record)
            .map(|s| s.query.clone())
            .unwrap_or_else(|| http_structure::parse_query(&record.url));
        if query.is_empty() {
            return ui::empty_pane_label("No Query Parameters", &palette).into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .child(ui::table(
                &["Key", "Value"],
                pair_rows("req-query-tab", &query, cx),
                &palette,
            ))
            .into_any_element()
    }

    /// Proxyman-style Request -> Cookies tab: parsed Cookie header table.
    pub(crate) fn render_request_cookies(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let cookies = self
            .cached_request_structure(record)
            .map(|s| s.cookies.clone())
            .unwrap_or_default();
        if cookies.is_empty() {
            return ui::empty_pane_label("No Cookies", &palette).into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .child(ui::table(
                &["Name", "Value"],
                pair_rows("req-cookies-tab", &cookies, cx),
                &palette,
            ))
            .into_any_element()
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
            let label = if self.record.is_none() && self.load_error.is_some() {
                "Unavailable"
            } else if self.record.is_none() {
                "Loading…"
            } else {
                "Empty Body"
            };
            return ui::empty_pane_label(label, &palette).into_any_element();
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
                        children.push(self.request_body.clone().into_any_element());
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
                .gap(px(8.0))
                .p(px(10.0))
                .children(children)
                .into_any_element();
        }
        let unavailable = request.body_unavailable.unwrap_or(false);
        if request.body.is_empty() && !unavailable {
            if let Some(cf) = custom_fields {
                return div()
                    .flex_1()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(ui::empty_pane_label("Empty Body", &palette))
                    .child(div().p(px(10.0)).child(cf))
                    .into_any_element();
            }
            return ui::empty_pane_label("Empty Body", &palette).into_any_element();
        }
        if self.record.is_some() && self.hydrated_request {
            if let Some(cf) = custom_fields {
                return div()
                    .flex_1()
                    .size_full()
                    .flex()
                    .flex_col()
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
                            .p(px(10.0))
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
                .child(self.request_body.clone())
                .into_any_element();
        }
        ui::empty_pane_label("Loading…", &palette).into_any_element()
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
            let label = if self.record.is_none() && self.load_error.is_some() {
                "Unavailable"
            } else if self.record.is_none() {
                "Loading…"
            } else {
                "No Request Data"
            };
            return ui::empty_pane_label(label, &palette).into_any_element();
        };
        let mono = ui::mono_font(cx);
        let proto = http_version_label(record);
        let target = raw_request_target(&record.url);
        let method_color = palette.method_color(&record.method).to_hsla();
        let start_line = div()
            .flex()
            .flex_wrap()
            .items_baseline()
            .gap(px(6.0))
            .font_family(mono.clone())
            .text_size(px(crate::theme::typography::CODE - 0.5))
            .child(
                ui::selectable_text("req-raw-method", record.method.clone())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(method_color),
            )
            .child(
                ui::selectable_text("req-raw-target", target.to_string())
                    .text_color(palette.text.to_hsla()),
            )
            .child(
                ui::selectable_text("req-raw-proto", proto.to_string())
                    .text_color(palette.muted.to_hsla()),
            )
            .into_any_element();
        render_raw_http_view(
            "req-raw",
            start_line,
            &request.headers,
            Some(request.body.as_str()),
            request.body_unavailable.unwrap_or(false),
            format_raw_request(record),
            cx,
        )
    }

    /// Proxyman-style Response -> Headers tab: full-pane table-bordered Key/Value grid.
    pub(crate) fn render_response_headers(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let headers = record
            .response
            .as_ref()
            .map_or(&[][..], |r| r.headers.as_slice());
        if headers.is_empty() {
            return ui::empty_pane_label("No Response Headers", &palette).into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .p(px(10.0))
            .child(ui::table(
                &["Key", "Value"],
                header_table_rows("res-hdr", headers, cx),
                &palette,
            ))
            .into_any_element()
    }

    /// Proxyman-style Response -> Set-Cookie tab: 2-column `Key | Value` table with bold
    /// cookie `name | value` rows followed by indented attribute rows (`HttpOnly`, `SameSite`,
    /// `Partitioned`, `Secure`, `Path`, `Domain`, `Expires`).
    pub(crate) fn render_response_set_cookie(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let cookies = record
            .response
            .as_ref()
            .map(|r| {
                http_structure::parse_set_cookie(&http_structure::header_values(
                    &r.headers,
                    "set-cookie",
                ))
            })
            .unwrap_or_default();
        if cookies.is_empty() {
            return ui::empty_pane_label("No Set-Cookie Headers", &palette).into_any_element();
        }
        let header = div()
            .flex()
            .items_stretch()
            .bg(palette.raised.to_hsla())
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .text_size(px(crate::theme::typography::COLUMN_HEADING))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.text_secondary.to_hsla())
            .child(
                div()
                    .w(px(190.0))
                    .flex_shrink_0()
                    .px(px(10.0))
                    .py(px(5.0))
                    .border_r_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .child("Key"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px(px(10.0))
                    .py(px(5.0))
                    .child("Value"),
            );

        let cookie_count = cookies.len();
        let groups = cookies.iter().enumerate().map(|(ci, cookie)| {
            let attrs = set_cookie_attribute_rows(cookie);
            let parent_row = div()
                .flex()
                .items_stretch()
                .bg(palette.raised.opacity(0.22).to_hsla())
                .child(
                    div()
                        .w(px(190.0))
                        .flex_shrink_0()
                        .px(px(10.0))
                        .py(px(6.0))
                        .border_r_1()
                        .border_color(palette.line_subtle.to_hsla())
                        .child(
                            ui::selectable_text(format!("res-sc-{ci}-name"), cookie.name.clone())
                                .font_weight(FontWeight::BOLD)
                                .text_color(palette.text.to_hsla()),
                        ),
                )
                .child(
                    div().flex_1().min_w_0().px(px(10.0)).py(px(6.0)).child(
                        ui::selectable_mono(format!("res-sc-{ci}-val"), cookie.value.clone(), cx)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla()),
                    ),
                );
            let attr_rows = attrs.into_iter().enumerate().map(|(ai, (k, v))| {
                div()
                    .flex()
                    .items_stretch()
                    .child(
                        div()
                            .w(px(190.0))
                            .flex_shrink_0()
                            .pl(px(24.0))
                            .pr(px(10.0))
                            .py(px(4.0))
                            .border_r_1()
                            .border_color(palette.line_subtle.to_hsla())
                            .child(
                                ui::selectable_text(format!("res-sc-{ci}-ak-{ai}"), k)
                                    .text_color(palette.text_secondary.to_hsla()),
                            ),
                    )
                    .child(
                        div().flex_1().min_w_0().px(px(10.0)).py(px(4.0)).child(
                            ui::selectable_text(format!("res-sc-{ci}-av-{ai}"), v)
                                .text_color(palette.text.to_hsla()),
                        ),
                    )
            });
            div()
                .flex()
                .flex_col()
                .pb(px(4.0))
                .when(ci + 1 < cookie_count, |d| {
                    d.border_b_1().border_color(palette.line.to_hsla())
                })
                .child(parent_row)
                .children(attr_rows)
        });

        div()
            .flex()
            .flex_col()
            .w_full()
            .child(header)
            .children(groups)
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
        let palette = ActiveStreamglassTheme::palette(cx);
        let custom_fields = self.render_custom_fields(InspectorTab::Response, cx);
        let Some(response) = record.response.as_ref() else {
            let label = if self.record.is_none() && self.load_error.is_some() {
                "Unavailable"
            } else if self.record.is_none() {
                "Loading…"
            } else {
                "Waiting for response…"
            };
            return ui::empty_pane_label(label, &palette).into_any_element();
        };
        let has_image = self.image.as_ref().is_some_and(|i| i.preview.is_some());
        let decoded_panel =
            (self.decode.shown || self.decode.error.is_some()).then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .p(px(10.0))
                    .border_t_1()
                    .border_color(palette.line.to_hsla())
                    .children(
                        self.decode
                            .error
                            .clone()
                            .map(|e| ui::selectable_error_text("res-decode-error", e, &palette)),
                    )
                    .children(self.decode.shown.then(|| {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .children(self.decode.warning.clone().filter(|w| !w.is_empty()).map(
                                |w| {
                                    ui::selectable_muted("res-decode-warn", w, &palette)
                                        .text_size(px(11.0))
                                },
                            ))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_secondary.to_hsla())
                                    .child("Decoded body"),
                            )
                            .child(self.decoded_body.clone())
                    }))
            });

        if has_image {
            let mut children: Vec<AnyElement> =
                vec![self.view_toggle(MessageSide::Response, self.response_mode, cx)];
            match self.response_mode {
                BodyMode::Raw => {
                    if self.record.is_some() && self.hydrated_response {
                        children.push(self.response_body.clone().into_any_element());
                    }
                }
                BodyMode::Structured => {
                    children.extend(self.image_section(cx));
                }
            }
            children.extend(decoded_panel.map(IntoElement::into_any_element));
            children.extend(custom_fields);
            return div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(10.0))
                .children(children)
                .into_any_element();
        }
        let unavailable = response.body_unavailable.unwrap_or(false);
        if response.body.is_empty() && !unavailable {
            if decoded_panel.is_none() && custom_fields.is_none() {
                return ui::empty_pane_label("Empty Body", &palette).into_any_element();
            }
            return div()
                .flex_1()
                .size_full()
                .flex()
                .flex_col()
                .child(ui::empty_pane_label("Empty Body", &palette))
                .children(decoded_panel)
                .children(custom_fields.map(|cf| div().p(px(10.0)).child(cf)))
                .into_any_element();
        }
        if self.record.is_some() && self.hydrated_response {
            if decoded_panel.is_none() && custom_fields.is_none() {
                return div()
                    .flex_1()
                    .size_full()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.response_body.clone())
                    .into_any_element();
            }
            return div()
                .flex_1()
                .size_full()
                .min_h_0()
                .flex()
                .flex_col()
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
                        .p(px(10.0))
                        .border_t_1()
                        .border_color(palette.line.to_hsla())
                        .child(cf)
                }))
                .into_any_element();
        }
        ui::empty_pane_label("Loading…", &palette).into_any_element()
    }

    /// Proxyman-style Response -> Raw tab: syntax-colored HTTP wire view (HTTP/1.1 + colored
    /// status, green header names, warm header values, crisp monospace body).
    pub(crate) fn render_response_raw(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let Some(response) = record.response.as_ref() else {
            let label = if self.record.is_none() && self.load_error.is_some() {
                "Unavailable"
            } else if self.record.is_none() {
                "Loading…"
            } else {
                "Waiting for response…"
            };
            return ui::empty_pane_label(label, &palette).into_any_element();
        };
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
            .gap(px(6.0))
            .font_family(mono.clone())
            .text_size(px(crate::theme::typography::CODE - 0.5))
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
        render_raw_http_view(
            "res-raw",
            start_line,
            &response.headers,
            Some(response.body.as_str()),
            response.body_unavailable.unwrap_or(false),
            format_raw_response(record),
            cx,
        )
    }

    /// Compact inline "Decode" button for the Response pane header bar.
    pub(crate) fn render_decode_header_button(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let has_response = record.response.is_some();
        if !has_response {
            return None;
        }
        let busy = self.decode.busy;
        let record_id = record.id.clone();
        Some(
            Button::new("decode-response-inline")
                .label("Decode")
                .icon(IconName::KeyRound)
                .ghost()
                .xsmall()
                .loading(busy)
                .disabled(busy)
                .when(!busy, |b| b.cursor_pointer())
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.decode_response(record_id.clone(), has_response, window, cx)
                }))
                .into_any_element(),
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
                .gap(px(4.0))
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
            .gap(px(4.0))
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
        let caption = match preview.dimensions {
            Some((w, h)) => {
                format!(
                    "{} · {w}×{h} · {}",
                    preview.mime,
                    format_size(Some(preview.bytes.len() as f64))
                )
            }
            None => format!(
                "{} · {}",
                preview.mime,
                format_size(Some(preview.bytes.len() as f64))
            ),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(ui::h3("Image", &palette))
                .child(
                    div()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(palette.line.to_hsla())
                        .bg(palette.raised.to_hsla())
                        .child(
                            img(image.clone())
                                .w(px(width))
                                .h(px(height))
                                .object_fit(ObjectFit::Contain),
                        ),
                )
                .child(
                    ui::selectable_muted("res-image-caption", caption, &palette)
                        .text_size(px(11.0)),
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
                .gap(px(4.0))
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
            .gap(px(4.0))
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
            .gap(px(6.0))
            .pt(px(8.0))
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
            .children(
                self.decode
                    .error
                    .clone()
                    .map(|e| ui::selectable_error_text("res-decode-error", e, &palette)),
            )
            .children(self.decode.shown.then(|| {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(
                        self.decode
                            .warning
                            .clone()
                            .filter(|w| !w.is_empty())
                            .map(|w| {
                                ui::selectable_muted("res-decode-warn", w, &palette)
                                    .text_size(px(11.0))
                            }),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Decoded body"),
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
