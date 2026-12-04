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
    AnyElement, App, Context, FontWeight, IntoElement, ObjectFit, ParentElement as _, SharedString,
    Styled as _, StyledImage as _, Window, div, img,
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
