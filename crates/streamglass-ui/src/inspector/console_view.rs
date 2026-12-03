//! Console tab: script output for this request (port of the `console` branch of `App.tsx`'s
//! `Inspector`, extended with per-entry levels).
//!
//! Script `console.log` / `warn` / `error` lines and rule errors arrive in `record.logs`
//! (strings, or objects with `level`/`type` and `message`/`text`). Custom-field script notes
//! come from the row's engine-extracted fields. The full log array is also shown in the
//! read-only [`super::CodeViewer`]. Script editing opens the Scripts window.

use std::str::FromStr;

use crate::zoom::px;
use gpui_kit::{
    AnyElement, Context, IntoElement, ParentElement as _, SharedString, Styled as _, div,
};
use serde_json::Value;
use streamglass_core::CaptureRecord;

use super::{InspectorPanel, custom_fields, ui};
use crate::theme::ActiveStreamglassTheme;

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

impl InspectorPanel {
    pub(crate) fn render_console(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut children: Vec<AnyElement> = Vec::new();
        children.push(ui::h3("Script console", &palette).into_any_element());

        let has_logs = record.logs.as_ref().is_some_and(|logs| !logs.is_empty());
        if !has_logs {
            children.push(
                ui::selectable_muted("con-empty", "No script output for this request.", &palette)
                    .into_any_element(),
            );
        } else if self.record.is_some() && self.hydrated_console {
            children.push(self.console.clone().into_any_element());
        } else {
            children
                .push(ui::selectable_muted("con-loading", "Loading…", &palette).into_any_element());
        }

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
        if !notes.is_empty() {
            children.push(ui::h3("Custom field scripts", &palette).into_any_element());
            children.push(ui::dl(notes).into_any_element());
        }

        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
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
