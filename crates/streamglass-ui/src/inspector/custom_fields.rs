//! Custom fields card shown above inspector tab content (port of `CustomFieldsSection` in
//! `frontend/src/CustomFields.tsx` and the `fieldsForTab` / `locationText` / `prettyValue` /
//! `stateText` helpers in `custom-fields.mjs`). Values are engine-extracted; this only
//! labels and arranges them. Editing lives in Tools ▸ Custom Fields.

use serde_json::Value;
use streamglass_core::{CustomFieldResult, FieldLocationSummary};

use crate::state::InspectorTab;

/// `fieldSources`: id → (label, tab).
#[must_use]
pub fn source_info(id: &str) -> Option<(&'static str, InspectorTab)> {
    Some(match id {
        "response" => ("Response body", InspectorTab::Response),
        "request" => ("Request body", InspectorTab::Request),
        "event" => ("SSE events", InspectorTab::Events),
        "responseHeader" => ("Response header", InspectorTab::Response),
        "requestHeader" => ("Request header", InspectorTab::Request),
        _ => return None,
    })
}

/// `sourceLabel(id)`.
#[must_use]
pub fn source_label(id: &str) -> String {
    source_info(id).map_or_else(|| id.to_string(), |(label, _)| label.to_string())
}

/// `locationText(location)`: `Response body · $.data.id`.
#[must_use]
pub fn location_text(location: &FieldLocationSummary) -> String {
    format!("{} · {}", source_label(&location.source), location.path)
}

/// Parse the row's `fields` JSON into engine results, skipping malformed entries.
#[must_use]
pub fn parse_fields(fields: Option<&[Value]>) -> Vec<CustomFieldResult> {
    fields
        .map(|list| {
            list.iter()
                .filter_map(|value| serde_json::from_value(value.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `fieldsForTab(fields, tab)`: Overview shows every field; other tabs show fields read from
/// that tab's content.
#[must_use]
pub fn fields_for_tab(fields: &[CustomFieldResult], tab: InspectorTab) -> Vec<&CustomFieldResult> {
    if tab == InspectorTab::Overview {
        return fields.iter().collect();
    }
    fields
        .iter()
        .filter(|field| {
            field
                .locations
                .iter()
                .any(|l| source_info(&l.source).is_some_and(|(_, t)| t == tab))
        })
        .collect()
}

/// `prettyValue(value)`: pretty JSON for objects/arrays, `None` for scalars or invalid JSON.
#[must_use]
pub fn pretty_value(value: &str) -> Option<String> {
    match serde_json::from_str::<Value>(value) {
        Ok(parsed @ (Value::Object(_) | Value::Array(_))) => {
            serde_json::to_string_pretty(&parsed).ok()
        }
        _ => None,
    }
}

/// `stateText(field)`.
#[must_use]
pub fn state_text(field: &CustomFieldResult) -> String {
    match field.state.as_str() {
        "pending" => field
            .note
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Waiting for content".into()),
        "unknown" => field
            .note
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "Content is unavailable".into()),
        "missing" => "Not found".into(),
        _ => String::new(),
    }
}

/// The small note under a field's values: `First N of M[+]` or `Shortened`.
#[must_use]
pub fn values_note(field: &CustomFieldResult) -> Option<String> {
    if field.count > field.values.len() {
        return Some(format!(
            "First {} of {}{}",
            field.values.len(),
            field.count,
            if field.limited { "+" } else { "" }
        ));
    }
    if field.limited && !field.summaries.iter().any(Option::is_some) {
        return Some("Shortened".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(id: &str, sources: &[&str]) -> CustomFieldResult {
        CustomFieldResult {
            id: id.into(),
            name: id.into(),
            locations: sources
                .iter()
                .map(|s| FieldLocationSummary {
                    source: s.to_string(),
                    path: "$.id".into(),
                })
                .collect(),
            values: vec!["1".into()],
            summaries: vec![None],
            count: 1,
            state: "found".into(),
            limited: false,
            note: None,
        }
    }

    #[test]
    fn filters_by_tab_and_labels_locations() {
        let fields = vec![
            field("a", &["response"]),
            field("b", &["requestHeader"]),
            field("c", &["event"]),
        ];
        assert_eq!(fields_for_tab(&fields, InspectorTab::Overview).len(), 3);
        assert_eq!(fields_for_tab(&fields, InspectorTab::Request)[0].id, "b");
        assert_eq!(fields_for_tab(&fields, InspectorTab::Events)[0].id, "c");
        assert!(fields_for_tab(&fields, InspectorTab::Console).is_empty());
        assert_eq!(
            location_text(&fields[0].locations[0]),
            "Response body · $.id"
        );
        assert_eq!(source_label("custom"), "custom");
    }

    #[test]
    fn values_and_states() {
        assert_eq!(
            pretty_value("{\"a\":1}").as_deref(),
            Some("{\n  \"a\": 1\n}")
        );
        assert_eq!(pretty_value("42"), None);
        assert_eq!(pretty_value("not json"), None);
        let mut f = field("x", &["response"]);
        f.state = "pending".into();
        assert_eq!(state_text(&f), "Waiting for content");
        f.state = "missing".into();
        assert_eq!(state_text(&f), "Not found");
        f.count = 5;
        f.limited = true;
        assert_eq!(values_note(&f).as_deref(), Some("First 1 of 5+"));
        let parsed = parse_fields(Some(&[
            serde_json::to_value(field("z", &["request"])).unwrap(),
            Value::Null,
        ]));
        assert_eq!(parsed.len(), 1);
    }
}
