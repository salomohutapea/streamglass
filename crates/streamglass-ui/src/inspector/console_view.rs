//! Console tab: script output for this request (port of the `console` branch of `App.tsx`'s
//! `Inspector`, extended with per-entry levels).
//!
//! Script `console.log` / `warn` / `error` lines and rule errors arrive in `record.logs`
//! (strings, or objects with `level`/`type` and `message`/`text`). Custom-field script notes
//! come from the row's engine-extracted fields. The full log array is also shown in the
//! read-only [`super::CodeViewer`]. Script editing opens the Scripts window.

use std::str::FromStr;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClipboardItem, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, Role, SharedString, StatefulInteractiveElement as _, Styled as _, div,
};
use serde_json::Value;
use streamglass_core::CaptureRecord;

use super::{InspectorPanel, custom_fields, ui};
use crate::theme::{ActiveStreamglassTheme, Color, StreamglassPalette, metrics, radii, space};

/// Cap rendered console rows so verbose script runs never stall layout; the full payload remains
/// available in the collapsible Raw log payload viewer and Copy all.
const CONSOLE_ROW_CAP: usize = 500;
const CONSOLE_ROW_GROUP: &str = "con-log-row";

/// Severity of one console entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Log,
    Warn,
    Error,
}

impl LogLevel {
    /// Returns the lowercase display label for this severity level.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

impl FromStr for LogLevel {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.trim().to_ascii_lowercase().as_str() {
            "log" | "info" | "debug" => Ok(Self::Log),
            "warn" | "warning" => Ok(Self::Warn),
            "error" | "exception" => Ok(Self::Error),
            _ => Err(()),
        }
    }
}

/// One console line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    pub level: LogLevel,
    pub source: Option<String>,
    pub message: String,
}

/// Classify a raw log value. Strings may carry a `[warn]` / `warn:` / `Error:` prefix.
#[must_use]
pub fn parse_entry(value: &Value) -> LogEntry {
    match value {
        Value::Object(map) => {
            let text = |key: &str| map.get(key).and_then(Value::as_str);
            let level = text("level")
                .or_else(|| text("type"))
                .and_then(|l| l.parse::<LogLevel>().ok())
                .unwrap_or(LogLevel::Log);
            let message = text("message")
                .or_else(|| text("text"))
                .or_else(|| text("error"))
                .map(str::to_string)
                .unwrap_or_else(|| serde_json::to_string(map).unwrap_or_default());
            let source = text("rule")
                .or_else(|| text("source"))
                .or_else(|| text("script"))
                .map(str::to_string);
            LogEntry {
                level,
                source,
                message,
            }
        }
        Value::String(text) => {
            let trimmed = text.trim_start();
            let lower = trimmed.to_ascii_lowercase();
            let prefixed = |tag: &str| {
                [format!("[{tag}]"), format!("{tag}:")]
                    .into_iter()
                    .find(|p| lower.starts_with(p.as_str()))
                    .map(|p| trimmed[p.len()..].trim_start().to_string())
            };
            let (level, message) = if let Some(rest) = prefixed("error") {
                (LogLevel::Error, rest)
            } else if let Some(rest) = prefixed("warn").or_else(|| prefixed("warning")) {
                (LogLevel::Warn, rest)
            } else if lower.starts_with("typeerror")
                || lower.starts_with("referenceerror")
                || lower.starts_with("syntaxerror")
            {
                (LogLevel::Error, trimmed.to_string())
            } else {
                (LogLevel::Log, text.clone())
            };
            LogEntry {
                level,
                source: None,
                message,
            }
        }
        other => LogEntry {
            level: LogLevel::Log,
            source: None,
            message: other.to_string(),
        },
    }
}

/// Counts per level (`log`, `warn`, `error`).
#[must_use]
pub fn level_counts(entries: &[LogEntry]) -> (usize, usize, usize) {
    entries
        .iter()
        .fold((0, 0, 0), |(l, w, e), entry| match entry.level {
            LogLevel::Log => (l + 1, w, e),
            LogLevel::Warn => (l, w + 1, e),
            LogLevel::Error => (l, w, e + 1),
        })
}

fn count_pill(
    glyph: Option<IconName>,
    label: String,
    tone: Color,
    tinted: bool,
    palette: &StreamglassPalette,
) -> AnyElement {
    let (bg, border) = if tinted {
        (tone.mix(palette.bg, 10.0), tone.mix(palette.line, 38.0))
    } else {
        (palette.raised, palette.line)
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap(px(space::XS))
        .px(px(space::SM))
        .py(px(1.0)) // optical fit for compact summary chip
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(border.to_hsla())
        .bg(bg.to_hsla())
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tone.to_hsla())
        .when_some(glyph, |d, icon_name| {
            d.child(ui::icon(icon_name, 10.5, tone))
        })
        .child(SharedString::from(label))
        .into_any_element()
}

fn format_copy_all(entries: &[LogEntry]) -> String {
    entries
        .iter()
        .map(|entry| match entry.source.as_deref() {
            Some(src) if !src.is_empty() => {
                format!("[{}] ({src}) {}", entry.level.label(), entry.message)
            }
            _ => format!("[{}] {}", entry.level.label(), entry.message),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl InspectorPanel {
    pub(crate) fn render_console(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let raw_logs = record.logs.as_deref().unwrap_or(&[]);
        let has_logs = !raw_logs.is_empty();

        // Custom-field script notes (pending/unknown states with an engine note).
        let fields = {
            let store = self.store.read(cx);
            custom_fields::parse_fields(self.row(store).and_then(|row| row.fields.as_deref()))
        };
        let notes: Vec<AnyElement> = fields
            .iter()
            .filter(|f| f.note.as_deref().is_some_and(|n| !n.is_empty()))
            .enumerate()
            .map(|(i, f)| {
                ui::selectable_dl_row(
                    &format!("con-cf-{i}"),
                    SharedString::from(f.name.clone()),
                    f.note.clone().unwrap_or_default(),
                    &palette,
                )
            })
            .collect();

        if !has_logs && notes.is_empty() {
            return div()
                .flex_1()
                .size_full()
                .min_h(px(120.0))
                .flex()
                .items_center()
                .justify_center()
                .child(ui::empty_state(
                    IconName::Terminal,
                    Some("No script output"),
                    "Console logs and script errors for this request appear here.",
                    &palette,
                ))
                .into_any_element();
        }

        let mut children: Vec<AnyElement> = Vec::new();
        if !has_logs {
            children.push(ui::h3("Script console", &palette).into_any_element());
            children.push(
                ui::selectable_muted("con-empty", "No script output for this request.", &palette)
                    .into_any_element(),
            );
        } else {
            let entries: Vec<LogEntry> = raw_logs.iter().map(parse_entry).collect();
            let (log_count, warn_count, error_count) = level_counts(&entries);
            let copy_all = format_copy_all(&entries);
            let mut pills: Vec<AnyElement> = Vec::new();
            if error_count > 0 {
                let label = if error_count == 1 {
                    "1 error".to_string()
                } else {
                    format!("{error_count} errors")
                };
                pills.push(count_pill(
                    Some(IconName::CircleAlert),
                    label,
                    palette.danger,
                    true,
                    &palette,
                ));
            }
            if warn_count > 0 {
                pills.push(count_pill(
                    Some(IconName::TriangleAlert),
                    format!("{warn_count} warn"),
                    palette.q_warn,
                    true,
                    &palette,
                ));
            }
            if log_count > 0 {
                pills.push(count_pill(
                    None,
                    format!("{log_count} log"),
                    palette.text_secondary,
                    false,
                    &palette,
                ));
            }

            let header = div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(space::MD))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .child(ui::h3("Script console", &palette).pt(px(0.0)).pb(px(0.0)))
                        .children(pills),
                )
                .child(
                    Button::new("con-copy-all")
                        .icon(IconName::Copy)
                        .label("Copy all")
                        .ghost()
                        .xsmall()
                        .cursor_pointer()
                        .tooltip("Copy all console entries")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_all.clone()));
                            this.toast("Copied console output".into(), cx);
                        })),
                );
            children.push(header.into_any_element());

            let visible_count = entries.len().min(CONSOLE_ROW_CAP);
            let hover_bg = palette.hover.to_hsla();
            let row_hover = palette.hover.opacity(0.45).to_hsla();
            let mut rows: Vec<AnyElement> = Vec::with_capacity(visible_count);
            for (i, entry) in entries.iter().take(CONSOLE_ROW_CAP).enumerate() {
                let (glyph, tag, accent, row_bg, msg_color) = match entry.level {
                    LogLevel::Error => (
                        IconName::CircleAlert,
                        "ERR",
                        palette.danger,
                        Some(palette.danger.mix(palette.bg, 9.0)),
                        palette.danger,
                    ),
                    LogLevel::Warn => (
                        IconName::TriangleAlert,
                        "WARN",
                        palette.q_warn,
                        Some(palette.q_warn.mix(palette.bg, 8.0)),
                        palette.text,
                    ),
                    LogLevel::Log => (
                        IconName::ChevronRight,
                        "LOG",
                        palette.muted,
                        (i % 2 == 1).then(|| palette.raised.opacity(0.24)),
                        palette.text,
                    ),
                };
                let bar_color = match entry.level {
                    LogLevel::Error => palette.danger,
                    LogLevel::Warn => palette.q_warn,
                    LogLevel::Log => Color::TRANSPARENT,
                };
                let copy_msg = entry.message.clone();
                let copy_btn = div()
                    .id(SharedString::from(format!("con-copy-{i}")))
                    .role(Role::Button)
                    .aria_label("Copy message")
                    .absolute()
                    .top(px(space::XS))
                    .right(px(space::SM))
                    .size(px(metrics::CONTROL_SM))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radii::BADGE))
                    .border_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .bg(palette.raised.to_hsla())
                    .cursor_pointer()
                    .invisible()
                    .group_hover(CONSOLE_ROW_GROUP, |s| s.visible())
                    .hover(move |s| s.bg(hover_bg))
                    .tooltip(|window, cx| Tooltip::new("Copy message").build(window, cx))
                    .child(ui::icon(
                        IconName::Copy,
                        metrics::ICON_SM,
                        palette.text_secondary,
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_msg.clone()));
                        this.toast("Copied log entry".into(), cx);
                    }));

                let msg_el = ui::selectable_mono(format!("con-msg-{i}"), entry.message.clone(), cx)
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .line_height(px(17.0))
                    .text_color(msg_color.to_hsla());

                rows.push(
                    div()
                        .group(CONSOLE_ROW_GROUP)
                        .relative()
                        .flex()
                        .items_start()
                        .gap(px(space::MD))
                        .pl(px(space::LG))
                        .pr(px(space::MD))
                        .py(px(space::SM))
                        .when_some(row_bg, |d, bg| d.bg(bg.to_hsla()))
                        .hover(move |s| s.bg(row_hover))
                        .when(
                            i + 1 < visible_count || entries.len() > CONSOLE_ROW_CAP,
                            |d| d.border_b_1().border_color(palette.line_subtle.to_hsla()),
                        )
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left_0()
                                .w(px(2.0))
                                .bg(bar_color.to_hsla()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .pt(px(2.0)) // optical baseline align with first line of mono text
                                .flex()
                                .items_center()
                                .gap(px(space::XS))
                                .w(px(46.0))
                                .child(ui::icon(glyph, 11.5, accent))
                                .child(
                                    ui::mono(tag, cx)
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(accent.to_hsla()),
                                ),
                        )
                        .when_some(entry.source.as_ref().filter(|s| !s.is_empty()), |d, src| {
                            let tip = src.clone();
                            d.child(
                                div()
                                    .id(SharedString::from(format!("con-src-{i}")))
                                    .flex_none()
                                    .max_w(px(130.0))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .whitespace_nowrap()
                                    .px(px(space::SM))
                                    .py(px(1.0))
                                    .rounded(px(radii::BADGE))
                                    .border_1()
                                    .border_color(palette.line.to_hsla())
                                    .bg(palette.raised.to_hsla())
                                    .text_size(px(10.5))
                                    .text_color(palette.text_secondary.to_hsla())
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tip.clone()).build(window, cx)
                                    })
                                    .child(SharedString::from(src.clone())),
                            )
                        })
                        .child(msg_el)
                        .child(copy_btn)
                        .into_any_element(),
                );
            }

            let truncated_footer = (entries.len() > CONSOLE_ROW_CAP).then(|| {
                div()
                    .px(px(space::LG))
                    .py(px(space::SM))
                    .bg(palette.raised.opacity(0.35).to_hsla())
                    .text_size(px(11.0))
                    .text_color(palette.muted.to_hsla())
                    .child(SharedString::from(format!(
                        "Showing first {CONSOLE_ROW_CAP} of {} entries. Expand Raw log payload or use Copy all for the full output.",
                        entries.len()
                    )))
            });

            children.push(
                div()
                    .flex()
                    .flex_col()
                    .rounded(px(radii::CARD))
                    .border_1()
                    .border_color(palette.line.to_hsla())
                    .bg(palette.panel.to_hsla())
                    .overflow_hidden()
                    .children(rows)
                    .children(truncated_footer)
                    .into_any_element(),
            );

            // Collapsible full JSON payload in the read-only CodeViewer (supports ⌘F search).
            let raw_key = "console-raw-json";
            let raw_open = self.is_open(raw_key, false);
            let raw_header = ui::disclosure_header(
                "disclosure-console-raw-json",
                format!("Raw log payload ({})", entries.len()),
                raw_open,
                &palette,
                cx.listener(move |this, _, _, cx| this.toggle(raw_key.into(), false, cx)),
            );
            let raw_body = raw_open.then(|| {
                if self.record.is_some() && self.hydrated_console {
                    self.console.clone().into_any_element()
                } else {
                    ui::selectable_muted("con-loading", "Loading", &palette).into_any_element()
                }
            });
            children.push(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::XS))
                    .child(raw_header)
                    .children(raw_body)
                    .into_any_element(),
            );
        }

        if !notes.is_empty() {
            children.push(ui::h3("Custom field scripts", &palette).into_any_element());
            children.push(ui::dl_boxed(notes, &palette).into_any_element());
        }

        div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .children(children)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn classifies_entries() {
        assert_eq!(parse_entry(&json!("hello")).level, LogLevel::Log);
        let warn = parse_entry(&json!("[warn] slow"));
        assert_eq!(
            (warn.level, warn.message.as_str()),
            (LogLevel::Warn, "slow")
        );
        assert_eq!(parse_entry(&json!("Error: boom")).level, LogLevel::Error);
        assert_eq!(
            parse_entry(&json!("TypeError: x is undefined")).level,
            LogLevel::Error
        );
        let object = parse_entry(&json!({"level": "warning", "message": "m", "rule": "r1"}));
        assert_eq!(
            object,
            LogEntry {
                level: LogLevel::Warn,
                source: Some("r1".into()),
                message: "m".into()
            }
        );
        let entries = vec![
            parse_entry(&json!("a")),
            parse_entry(&json!("error: b")),
            parse_entry(&json!(3)),
        ];
        assert_eq!(level_counts(&entries), (2, 0, 1));
    }
}
