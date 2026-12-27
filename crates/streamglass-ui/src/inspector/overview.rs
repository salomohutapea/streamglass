//! Overview tab and the encrypted tunnel card (port of the Overview branch of `App.tsx`'s
//! `Inspector`, `OverviewDetails`, `TlsFailureCallout` and `CustomFieldsSection`).
//!
//! Display only. The only actions are the TLS allowlist quick actions (validated by the
//! engine through `settings_update`), opening Settings / Connect a Device / Tools windows, and
//! copying the URL to the clipboard.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, Styled as _, div,
};
use streamglass_core::{CaptureRecord, HttpMessage, TlsFailureInfo};

use super::custom_fields;
use super::http_structure::{self, format_size};
use super::ui;
use super::{InspectorPanel, TimingWaterfall};
use crate::bridge::{ToolId, UtilityWindowRoute};
use crate::state::{AppStore, InspectorTab, format_duration};
use crate::theme::{ActiveStreamglassTheme, StreamglassPalette, radii, space, typography};

/// Hover group of one custom-field block (reveals its per-value copy buttons).
const FIELD_GROUP: &str = "inspector-custom-field";
/// Hover group of one header line (row tint plus copy button).
const HEADER_ROW_GROUP: &str = "inspector-header-row";

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// Case-insensitive glob match where `*` matches any run of characters.
fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && p[pi] != '*' && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Whether an allowlist entry covers `host` (`^pattern(?::\d+)?$`, case-insensitive). With
/// `allow_port`, a trailing `:<digits>` on the host is accepted.
#[must_use]
pub fn domain_covers(pattern: &str, host: &str, allow_port: bool) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    if glob_match(pattern, host) {
        return true;
    }
    allow_port
        && host.rsplit_once(':').is_some_and(|(name, port)| {
            !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
                && glob_match(pattern, name)
        })
}

/// `inspectionEnabled(host, port, tlsDomains)`.
#[must_use]
pub fn inspection_enabled(host: &str, port: Option<u16>, domains: &[String]) -> bool {
    if host.is_empty() {
        return false;
    }
    let with_port = port.map(|p| format!("{host}:{p}"));
    domains.iter().any(|d| {
        domain_covers(d, host, true)
            || with_port
                .as_deref()
                .is_some_and(|h| domain_covers(d, h, false))
    })
}

/// `CAUSES` in `TlsFailure.tsx`.
#[must_use]
pub fn tls_cause_text(cause: &str) -> &'static str {
    match cause {
        "untrusted-ca" => "Certificate not trusted yet.",
        "pinning" => "Likely certificate pinning.",
        "closed-after-handshake" => "Closed after handshake. Likely pinning.",
        "protocol" => "No shared TLS version or cipher.",
        _ => "Cause unknown.",
    }
}

/// Bulleted hints for a client-side TLS failure.
#[must_use]
pub fn tls_hints(cause: &str) -> Vec<&'static str> {
    match cause {
        "untrusted-ca" | "unknown" | "" => vec![
            "iOS: enable full trust in Settings → General → About → Certificate Trust Settings.",
            "Android 7+: apps need <certificates src=\"user\"/> in debug builds.",
        ],
        "pinning" | "closed-after-handshake" => {
            vec![
                "Disable pinning in debug builds.",
                "Or remove the host from the TLS allowlist.",
            ]
        }
        "protocol" => vec!["Client needs TLS 1.2+."],
        _ => Vec::new(),
    }
}

/// `ruleLabel` in `OverviewDetails`.
#[must_use]
pub fn rule_label(kind: &str) -> String {
    match kind {
        "map-remote" => "Map Remote".into(),
        "map-local" => "Map Local".into(),
        "rewrite" => "Rewrite".into(),
        "block" => "Block".into(),
        "breakpoint" => "Breakpoint".into(),
        "script" => "Script".into(),
        other => other.to_string(),
    }
}

/// Retention notice when a body is stored on disk, shortened, or not retained (never affects forwarding).
#[must_use]
pub fn retention_notice(label: &str, message: &HttpMessage) -> Option<String> {
    if message.has_stored_body() {
        let size_part = message
            .size
            .or(message.body_bytes)
            .or(message.encoded_size)
            .map(|b| format!(" ({})", format_size(Some(b as f64))))
            .unwrap_or_default();
        return Some(format!(
            "{label} body{size_part} was streamed and stored on disk. Open the Body tab to load it in full; body editing via breakpoints/rules is unavailable for bodies over 8 MiB."
        ));
    }
    if message.body_unavailable.unwrap_or(false) {
        let has_preview = message
            .body_preview
            .as_deref()
            .is_some_and(|p| !p.is_empty());
        let reason = message
            .body_unavailable_reason
            .as_deref()
            .filter(|r| !r.is_empty());
        if has_preview {
            let preview_bytes = message
                .body_preview_bytes
                .unwrap_or_else(|| message.body_preview.as_deref().map_or(0, str::len) as u64);
            let total_part = message
                .body_bytes
                .or(message.size)
                .or(message.encoded_size)
                .map(|b| format!(" of {}", format_size(Some(b as f64))))
                .unwrap_or_default();
            let reason_suffix = reason.map(|r| format!(" {r}")).unwrap_or_default();
            return Some(format!(
                "{label} body was not retained in full; showing a truncated preview of the first {}{total_part}.{reason_suffix} It was forwarded in full.",
                format_size(Some(preview_bytes as f64)),
            ));
        }
        return Some(match reason {
            Some(reason) => {
                format!("{label} body not retained: {reason} It was forwarded in full.")
            }
            None => {
                format!(
                    "{label} body streamed to the client and not retained. It was forwarded in full."
                )
            }
        });
    }
    if message.body_truncated.unwrap_or(false) {
        let total = message
            .body_bytes
            .or(message.size)
            .map(|b| format!(" of {}", format_size(Some(b as f64))))
            .unwrap_or_default();
        return Some(format!(
            "{label} body shortened in the capture{total}. It was forwarded in full."
        ));
    }
    None
}

/// Connection protocol facts the engine may attach (`httpVersion`, `alpn`, `tlsVersion`).
fn connection_extras(record: &CaptureRecord) -> Vec<(&'static str, String)> {
    let text = |key: &str| {
        record
            .extra
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    [
        ("Protocol", "httpVersion"),
        ("ALPN", "alpn"),
        ("TLS version", "tlsVersion"),
        ("Cipher", "tlsCipher"),
        ("Server name", "sni"),
    ]
    .into_iter()
    .filter_map(|(label, key)| text(key).map(|v| (label, v)))
    .collect()
}

fn device_label(record: &CaptureRecord, store: &AppStore) -> (String, String) {
    let id = record
        .device_id
        .clone()
        .filter(|d| !d.is_empty())
        .unwrap_or_else(|| record.device.clone());
    if id.is_empty() {
        return (String::new(), "Unknown".into());
    }
    let name = record
        .device_name
        .clone()
        .filter(|n| !n.is_empty() && !crate::state::is_loopback_device_id(n))
        .filter(|_| !store.prefs.device_labels.contains_key(&id));
    (
        id.clone(),
        name.unwrap_or_else(|| store.device_display_name(&id)),
    )
}

// ---------------------------------------------------------------------------
// Views
// ---------------------------------------------------------------------------

/// Danger-tinted callout for an engine error, so a failure stands out from the muted facts
/// around it instead of reading as one more line of text.
fn error_callout(id: &'static str, text: String, palette: &StreamglassPalette) -> AnyElement {
    div()
        .flex()
        .items_start()
        .gap(px(space::SM))
        .px(px(space::MD))
        .py(px(space::SM))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(palette.danger.opacity(0.35).to_hsla())
        .bg(palette.danger.opacity(0.08).to_hsla())
        .child(div().pt(px(space::XXS)).flex_shrink_0().child(ui::icon(
            IconName::TriangleAlert,
            13.0,
            palette.danger,
        )))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(ui::selectable_error_text(id, text, palette)),
        )
        .into_any_element()
}

impl InspectorPanel {
    /// `CustomFieldsSection`: engine-extracted fields read from this tab's content.
    pub(crate) fn render_custom_fields(
        &self,
        tab: InspectorTab,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let fields = {
            let store = self.store.read(cx);
            custom_fields::parse_fields(self.row(store).and_then(|row| row.fields.as_deref()))
        };
        let shown = custom_fields::fields_for_tab(&fields, tab);
        if shown.is_empty() {
            return None;
        }
        let record_id = self.record_id.clone();
        let rows: Vec<AnyElement> = shown
            .iter()
            .enumerate()
            .map(|(i, field)| {
                let location = field
                    .locations
                    .iter()
                    .map(custom_fields::location_text)
                    .collect::<Vec<_>>()
                    .join(", ");
                let state = custom_fields::state_text(field);
                let values: Vec<AnyElement> = field
                    .values
                    .iter()
                    .enumerate()
                    .map(|(j, value)| {
                        let text =
                            custom_fields::pretty_value(value).unwrap_or_else(|| value.clone());
                        div()
                            .relative()
                            .flex()
                            .items_start()
                            .child(
                                ui::selectable_mono(format!("ov-cf-{i}-val-{j}"), text.clone(), cx)
                                    .flex_1(),
                            )
                            .child(ui::hover_copy_button(
                                format!("ov-cf-{i}-copy-{j}"),
                                text,
                                format!("Copied {}", field.name),
                                FIELD_GROUP,
                                &palette,
                            ))
                            .into_any_element()
                    })
                    .collect();
                div()
                    .group(FIELD_GROUP)
                    .flex()
                    .flex_col()
                    .gap(px(space::XXS))
                    .pb(px(space::SM))
                    .when(i + 1 < shown.len(), |d| {
                        d.border_b_1().border_color(palette.line_subtle.to_hsla())
                    })
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(space::MD))
                            .child(
                                ui::selectable_text(
                                    format!("ov-cf-{i}-name"),
                                    SharedString::from(field.name.clone()),
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(
                                ui::selectable_muted(format!("ov-cf-{i}-loc"), location, &palette)
                                    .text_size(px(typography::BADGE)),
                            ),
                    )
                    .when(!state.is_empty(), |d| {
                        d.child(ui::selectable_muted(
                            format!("ov-cf-{i}-state"),
                            state,
                            &palette,
                        ))
                    })
                    .children(values)
                    .children(custom_fields::values_note(field).map(|n| {
                        ui::selectable_muted(format!("ov-cf-{i}-note"), n, &palette)
                            .text_size(px(typography::INSPECTOR_PILL))
                    }))
                    .into_any_element()
            })
            .collect();
        let edit = (tab == InspectorTab::Overview).then(|| {
            Button::new("edit-custom-fields")
                .label("Edit")
                .ghost()
                .small()
                .cursor_pointer()
                .tooltip("Edit in Tools ▸ Custom Fields")
                .on_click(cx.listener(move |_, _, _, cx| {
                    crate::request_route(
                        UtilityWindowRoute::Tools {
                            tool: Some(ToolId::CustomFields),
                            record_id: record_id.clone(),
                        },
                        cx,
                    );
                }))
        });
        Some(
            ui::card(&palette)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(ui::h3("Custom fields", &palette).pt(px(0.0)))
                        .children(edit),
                )
                .children(rows)
                .into_any_element(),
        )
    }

    /// Collapsible `Headers (N)` list (closed by default).
    pub(crate) fn render_headers(
        &self,
        key: &'static str,
        title: &str,
        headers: &[(String, String)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let open = self.is_open(key, false);
        let header = ui::disclosure_header(
            SharedString::from(format!("disclosure-{key}")),
            format!("{title} ({})", headers.len()),
            open,
            &palette,
            cx.listener(move |this, _, _, cx| this.toggle(key.into(), false, cx)),
        );
        let body = open.then(|| {
            if headers.is_empty() {
                return ui::selectable_muted(format!("hdr-{key}-empty"), "No headers", &palette)
                    .pl(px(space::XL))
                    .into_any_element();
            }
            let hover_fill = palette.hover.opacity(0.55).to_hsla();
            let key_w = ui::kv_key_col_width(self.request_pane_width()).min(ui::DT_WIDTH + 30.0);
            div()
                .flex()
                .flex_col()
                .pl(px(space::XL))
                .children(headers.iter().enumerate().map(|(i, (name, value))| {
                    div()
                        .relative()
                        .group(HEADER_ROW_GROUP)
                        .flex()
                        .items_start()
                        .gap(px(space::MD))
                        .min_w_0()
                        .px(px(space::XS))
                        .py(px(space::XXS))
                        .rounded(px(radii::BADGE))
                        .group_hover(HEADER_ROW_GROUP, move |s| s.bg(hover_fill))
                        .child(
                            ui::selectable_text(
                                format!("hdr-{key}-k-{i}"),
                                SharedString::from(name.clone()),
                            )
                            .w(px(key_w))
                            .flex_shrink_0()
                            .text_color(palette.text_secondary.to_hsla()),
                        )
                        .child(
                            ui::selectable_mono(format!("hdr-{key}-v-{i}"), value.clone(), cx)
                                .flex_1(),
                        )
                        .child(ui::hover_copy_button(
                            format!("hdr-{key}-copy-{i}"),
                            value.clone(),
                            format!("Copied {name} value"),
                            HEADER_ROW_GROUP,
                            &palette,
                        ))
                }))
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .child(header)
            .children(body)
            .into_any_element()
    }

    /// `TlsFailureCallout`.
    pub(crate) fn render_tls_failure(
        &self,
        failure: &TlsFailureInfo,
        host: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let server = failure.side == "server";
        let color = palette.q_warn;
        let hints = if server {
            Vec::new()
        } else {
            tls_hints(&failure.likely_cause)
        };
        let host_owned = host.to_string();
        let busy = self.busy;
        ui::card(&palette)
            .border_color(color.opacity(0.6).to_hsla())
            .bg(color.opacity(0.10).to_hsla())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(ui::icon(IconName::TriangleAlert, 15.0, color))
                    .child(ui::selectable_text(
                        "ov-tls-title",
                        format!("TLS failed ({})", if server { "server" } else { "client" }),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(space::XS))
                    .child(ui::selectable_text(
                        "ov-tls-desc",
                        if server {
                            "Origin TLS failed."
                        } else {
                            tls_cause_text(&failure.likely_cause)
                        },
                    ))
                    .child(ui::selectable_mono(
                        "ov-tls-reason",
                        failure.reason.clone(),
                        cx,
                    )),
            )
            .children(hints.into_iter().enumerate().map(|(i, hint)| {
                ui::selectable_text(format!("ov-tls-hint-{i}"), format!("• {hint}"))
                    .pl(px(space::MD))
            }))
            .when(!host.is_empty(), |d| {
                let tooltip = format!("Stop inspecting {host}");
                d.child(
                    div()
                        .flex()
                        .min_w_0()
                        .max_w_full()
                        .gap(px(space::SM))
                        .child(
                            Button::new("tls-stop-inspecting")
                                .label(format!("Stop inspecting {host}"))
                                .max_w_full()
                                .overflow_hidden()
                                .tooltip(tooltip)
                                .disabled(busy)
                                .when(!busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_from_allowlist(host_owned.clone(), cx)
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    /// Connection rows shared by the Overview and the tunnel card.
    fn identity_rows(
        &self,
        prefix: &str,
        record: &CaptureRecord,
        rows: &mut Vec<AnyElement>,
        cx: &App,
    ) {
        let palette = ActiveStreamglassTheme::palette(cx);
        if let Some(app) = record.application.as_ref().and_then(|a| a.name.clone()) {
            rows.push(ui::selectable_dl_row(
                &format!("{prefix}-app"),
                "Application",
                app,
                &palette,
            ));
        }
        let (id, name) = device_label(record, self.store.read(cx));
        let value = div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .min_w_0()
            .child(ui::icon(IconName::Smartphone, 12.0, palette.muted))
            .child(ui::selectable_text(format!("{prefix}-dev-v"), name))
            .when(
                !id.is_empty() && record.client_is_local == Some(true),
                |d| {
                    d.child(
                        ui::selectable_muted(format!("{prefix}-dev-local"), "local", &palette)
                            .text_size(px(typography::INSPECTOR_PILL)),
                    )
                },
            );
        rows.push(ui::dl_row_element(
            ui::selectable_text(format!("{prefix}-dev-k"), "Device").into_any_element(),
            value.into_any_element(),
            &palette,
        ));
    }

    pub(crate) fn render_overview(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut children: Vec<AnyElement> = Vec::new();
        children.extend(self.render_custom_fields(InspectorTab::Overview, cx));

        // Connection.
        children.push(ui::h3("Connection", &palette).into_any_element());
        // The URL is the one value people copy constantly, so its row carries the hover copy
        // button (same affordance as every other row) instead of a permanent button.
        let url_value = ui::selectable_text("ov-url-val", SharedString::from(record.url.clone()))
            .font_family(ui::mono_font(cx))
            .text_size(px(typography::CODE - 1.0));
        let method_color = palette.method_color(&record.method);
        let method_value = ui::selectable_text("ov-method-v", record.method.clone())
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(method_color.to_hsla());
        let mut rows = vec![
            ui::dl_row_copyable(
                "ov-url-copy",
                ui::selectable_text("ov-url-k", "URL").into_any_element(),
                url_value.into_any_element(),
                record.url.clone(),
                "Copied URL",
                &palette,
            ),
            ui::dl_row_element(
                ui::selectable_text("ov-method-k", "Method").into_any_element(),
                method_value.into_any_element(),
                &palette,
            ),
        ];
        if record.ssl_inspected == Some(true) {
            rows.push(ui::selectable_dl_row(
                "ov-sec",
                "Security",
                "SSL inspected",
                &palette,
            ));
        }
        for (i, (label, value)) in connection_extras(record).into_iter().enumerate() {
            rows.push(ui::selectable_dl_row(
                &format!("ov-extra-{i}"),
                label,
                value,
                &palette,
            ));
        }
        // Status leads with a dot in the same colour as the header pill and the table row.
        let status_text = record
            .status_code
            .map_or_else(|| "Waiting".to_string(), ui::format_status_with_reason);
        let status_color = super::panel::summary_status_color(record, &palette);
        rows.push(ui::dl_row_copyable(
            "ov-status-copy",
            ui::selectable_text("ov-status-k", "Status").into_any_element(),
            div()
                .flex()
                .items_center()
                .gap(px(space::SM))
                .min_w_0()
                .child(
                    div()
                        .size(px(7.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(status_color.to_hsla()),
                )
                .child(ui::selectable_text("ov-status-v", status_text.clone()))
                .into_any_element(),
            status_text,
            "Copied Status",
            &palette,
        ));
        rows.push(ui::selectable_dl_row(
            "ov-duration",
            "Duration",
            record
                .duration_ms
                .map_or_else(|| "—".to_string(), format_duration),
            &palette,
        ));
        self.identity_rows("ov", record, &mut rows, cx);
        children.push(ui::dl_boxed(rows, &palette).into_any_element());

        if let Some(failure) = &record.tls_failure {
            children.push(self.render_tls_failure(
                failure,
                record.host.as_deref().unwrap_or_default(),
                cx,
            ));
        }
        if let Some(error) = record.error.as_ref().filter(|e| !e.is_empty()) {
            children.push(error_callout("ov-error", error.clone(), &palette));
        }

        // Retention notices: capture limits never truncate forwarded data.
        let notices: Vec<String> = [
            record
                .request
                .as_ref()
                .and_then(|m| retention_notice("Request", m)),
            record
                .response
                .as_ref()
                .and_then(|m| retention_notice("Response", m)),
        ]
        .into_iter()
        .flatten()
        .collect();
        for (i, notice) in notices.into_iter().enumerate() {
            children.push(
                div()
                    .flex()
                    .items_start()
                    .gap(px(space::SM))
                    .child(ui::icon(IconName::Info, 13.0, palette.muted))
                    .child(
                        ui::selectable_muted(format!("ov-notice-{i}"), notice, &palette).flex_1(),
                    )
                    .into_any_element(),
            );
        }

        let response_headers = record
            .response
            .as_ref()
            .map_or(&[][..], |r| r.headers.as_slice());
        children.push(self.render_headers(
            "overview-response-headers",
            "Headers",
            response_headers,
            cx,
        ));

        let waterfall = TimingWaterfall::new(record.timings.as_ref());
        if !waterfall.is_empty() {
            children.push(waterfall.into_any_element());
        }
        children.extend(self.render_sse_timing(record, cx));

        // Applied rules.
        if let Some(rules) = record.applied_rules.as_ref().filter(|r| !r.is_empty()) {
            children.push(ui::h3("Applied rules", &palette).into_any_element());
            let rows = rules
                .iter()
                .enumerate()
                .map(|(i, rule)| {
                    let value = match rule.detail.as_deref().filter(|d| !d.is_empty()) {
                        Some(detail) => format!("{} — {detail}", rule.name),
                        None => rule.name.clone(),
                    };
                    ui::selectable_dl_row(
                        &format!("ov-rule-{i}"),
                        rule_label(&rule.rule_type),
                        value,
                        &palette,
                    )
                })
                .collect();
            children.push(ui::dl_boxed(rows, &palette).into_any_element());
        }

        // Sizes.
        children.push(ui::h3("Sizes", &palette).into_any_element());
        let request_size = record.request.as_ref().map_or_else(
            || "—".to_string(),
            |m| format_size(http_structure::message_size(m)),
        );
        let mut response_size = record.response.as_ref().map_or_else(
            || "—".to_string(),
            |m| format_size(http_structure::message_size(m)),
        );
        if let Some(encoding) = record
            .response
            .as_ref()
            .and_then(|r| http_structure::header_value(&r.headers, "content-encoding"))
            .filter(|e| !e.is_empty() && *e != "identity")
        {
            response_size.push_str(&format!(" ({encoding})"));
        }
        let mut size_rows = vec![
            ui::selectable_dl_row("ov-req-size", "Request body", request_size, &palette),
            ui::selectable_dl_row("ov-res-size", "Response body", response_size, &palette),
        ];
        if let Some(transfer) = record
            .response
            .as_ref()
            .and_then(http_structure::transfer_size)
        {
            size_rows.push(ui::selectable_dl_row(
                "ov-transfer",
                "Transfer",
                format_size(Some(transfer)),
                &palette,
            ));
        }
        children.push(ui::dl_boxed(size_rows, &palette).into_any_element());

        if let Some(request) = record.request.as_ref().filter(|r| !r.headers.is_empty()) {
            children.push(self.render_headers(
                "overview-request-headers",
                "Request headers",
                &request.headers,
                cx,
            ));
        }

        if let Some(note) = record.annotation.as_ref().filter(|a| !a.note.is_empty()) {
            children.push(ui::h3("Note", &palette).into_any_element());
            children.push(
                ui::selectable_text("ov-note", SharedString::from(note.note.clone()))
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .children(children)
            .into_any_element()
    }

    /// Opaque HTTPS tunnel: only connection facts and the inspection quick actions.
    pub(crate) fn render_tunnel(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let host = record.host.clone().unwrap_or_default();
        let enabled = {
            let domains = &self.store.read(cx).snapshot.settings.settings.tls_domains;
            inspection_enabled(&host, record.port, domains)
        };
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(
            ui::card(&palette)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::LG))
                        .child(ui::icon(IconName::LockKeyhole, 19.0, palette.muted).flex_shrink_0())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap(px(space::XXS))
                                .child(
                                    ui::selectable_text("tun-card-title", "Encrypted HTTPS connection")
                                        .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(ui::selectable_muted(
                                    "tun-card-sub",
                                    "Path, headers and bodies stay encrypted. Allowlist this host to inspect it.",
                                    &palette,
                                )),
                        ),
                )
                .into_any_element(),
        );
        let connection = if record.state == "interrupted" {
            "Interrupted for SSL inspection".to_string()
        } else {
            record.state.clone()
        };
        let mut rows = vec![
            ui::selectable_dl_row("tun-host", "Host", host.clone(), &palette),
            ui::selectable_dl_row(
                "tun-port",
                "Port",
                record
                    .port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "—".into()),
                &palette,
            ),
            ui::selectable_dl_row("tun-conn", "Connection", connection, &palette),
        ];
        self.identity_rows("tun", record, &mut rows, cx);
        children.push(
            ui::dl_boxed(rows, &palette)
                .mt(px(space::SM))
                .into_any_element(),
        );
        if let Some(failure) = &record.tls_failure {
            children.push(self.render_tls_failure(failure, &host, cx));
        }
        if let Some(error) = record.error.as_ref().filter(|e| !e.is_empty()) {
            children.push(error_callout("tun-error", error.clone(), &palette));
        }
        if let Some(reason) = record
            .interruption_reason
            .as_ref()
            .filter(|r| !r.is_empty())
        {
            children.push(
                ui::selectable_muted("tun-reason", reason.clone(), &palette).into_any_element(),
            );
        }
        let message = if enabled {
            "SSL inspection is enabled for this destination. New requests will be inspected when the client reconnects."
        } else {
            "Add this destination to the TLS allowlist in connection settings to inspect new requests."
        };
        let busy = self.busy;
        let target = host.clone();
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .pt(px(space::SM))
                .child(ui::selectable_muted("tun-msg-1", message, &palette))
                .child(ui::selectable_muted(
                    "tun-msg-2",
                    "Trust the Streamglass certificate on the client first.",
                    &palette,
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(space::SM))
                        .child(
                            Button::new("tunnel-inspection")
                                .label(if enabled {
                                    "SSL inspection settings"
                                } else {
                                    "Enable SSL inspection"
                                })
                                .disabled(busy)
                                .when(!busy, |b| b.cursor_pointer())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !target.is_empty() && !enabled {
                                        this.enable_inspection(target.clone(), cx);
                                    } else {
                                        this.open_tls_settings(cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new("tunnel-cert-setup")
                                .label("Certificate setup")
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.open_device_setup(cx))),
                        ),
                )
                .into_any_element(),
        );
        div()
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .children(children)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_coverage() {
        assert!(domain_covers("api.example.com", "api.example.com", true));
        assert!(domain_covers("*.example.com", "API.Example.com", true));
        assert!(domain_covers(
            "api.example.com",
            "api.example.com:8443",
            true
        ));
        assert!(!domain_covers(
            "api.example.com",
            "api.example.com:8443",
            false
        ));
        assert!(!domain_covers("example.com", "api.example.com", true));
        assert!(domain_covers(
            "api.example.com:8443",
            "api.example.com:8443",
            false
        ));
        assert!(inspection_enabled(
            "api.example.com",
            Some(443),
            &["*.example.com".into()]
        ));
        assert!(!inspection_enabled("", Some(443), &["*".into()]));
    }

    #[test]
    fn retention_and_labels() {
        let mut m = HttpMessage {
            body_truncated: Some(true),
            body_bytes: Some(2048),
            ..HttpMessage::default()
        };
        assert_eq!(
            retention_notice("Response", &m).unwrap(),
            "Response body shortened in the capture of 2.0 KB. It was forwarded in full."
        );
        m.body_truncated = None;
        assert!(retention_notice("Response", &m).is_none());
        assert_eq!(rule_label("map-remote"), "Map Remote");
        assert_eq!(tls_cause_text("pinning"), "Likely certificate pinning.");
    }
}
