//! Lossless JSON body helpers shared by the Paused window and the rule editors.
//!
//! Ports `F/json-viewer.mjs` `prepareJson` (lexical re-indent that keeps large integers and
//! exponent notation byte-exact), `F/editor-draft.mjs` `editableBody` / `resolvedBody`, and the
//! "Headers (JSON pairs)" textarea parsing from `F/PausedWindow.tsx`.

use serde_json::Value;

/// Result of [`prepare_json`]: formatted text, and whether the input was valid JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedJson {
    pub text: String,
    pub is_json: bool,
}

/// Lightweight body syntax classification for the JSON body editor toolbar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsonBodyStatus {
    Empty,
    ValidJson,
    InvalidJson(String),
    PlainText,
}

/// Inspect an editable body string for live JSON syntax feedback.
pub(crate) fn inspect_json_body(value: &str) -> JsonBodyStatus {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return JsonBodyStatus::Empty;
    }
    match serde_json::from_str::<serde::de::IgnoredAny>(trimmed) {
        Ok(_) => JsonBodyStatus::ValidJson,
        Err(err) if trimmed.starts_with(['{', '[']) => {
            JsonBodyStatus::InvalidJson(format!("Line {}, col {}", err.line(), err.column()))
        }
        Err(_) => JsonBodyStatus::PlainText,
    }
}

/// Indentation depth cap (`'  '.repeat(Math.min(depth, 100))`).
const MAX_INDENT_DEPTH: usize = 100;

/// Re-indent valid JSON two spaces per level without parsing numbers into floats, so
/// `12345678901234567890` and `1e400` survive byte-exact. Invalid JSON comes back unchanged
/// with `is_json: false`; an empty value reads "No body".
pub fn prepare_json(value: &str) -> PreparedJson {
    if value.is_empty() {
        return PreparedJson {
            text: "No body".into(),
            is_json: false,
        };
    }
    if serde_json::from_str::<serde::de::IgnoredAny>(value).is_err() {
        return PreparedJson {
            text: value.to_string(),
            is_json: false,
        };
    }
    let mut out = String::with_capacity(value.len() + value.len() / 4);
    let mut depth: usize = 0;
    let mut previous: Option<char> = None;
    let indent = |out: &mut String, depth: usize| {
        out.push('\n');
        for _ in 0..depth.min(MAX_INDENT_DEPTH) {
            out.push_str("  ");
        }
    };
    for token in JsonTokens::new(value) {
        let first = token.chars().next().unwrap_or(' ');
        let punct = token.len() == 1 && matches!(first, '{' | '}' | '[' | ']' | ',' | ':');
        if punct && (first == '}' || first == ']') {
            depth = depth.saturating_sub(1);
            if !matches!(previous, Some('{') | Some('[')) {
                indent(&mut out, depth);
            }
        } else if matches!(previous, Some('{') | Some('[') | Some(',')) {
            indent(&mut out, depth);
        }
        out.push_str(token);
        if punct && first == ':' {
            out.push(' ');
        }
        if punct && (first == '{' || first == '[') {
            depth += 1;
        }
        previous = Some(if punct { first } else { 'v' });
    }
    PreparedJson {
        text: out,
        is_json: true,
    }
}

/// Lexical JSON tokens (strings, numbers, literals, punctuation); whitespace is skipped.
struct JsonTokens<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> JsonTokens<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }
}

impl<'a> Iterator for JsonTokens<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<&'a str> {
        let bytes = self.text.as_bytes();
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
        if self.pos >= bytes.len() {
            return None;
        }
        let start = self.pos;
        match bytes[start] {
            b'"' => {
                let mut i = start + 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                self.pos = i.min(bytes.len());
            }
            b'{' | b'}' | b'[' | b']' | b',' | b':' => self.pos += 1,
            _ => {
                let mut i = start;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b'{' | b'}' | b'[' | b']' | b',' | b':' | b'"')
                {
                    i += 1;
                }
                self.pos = i.max(start + 1);
            }
        }
        Some(&self.text[start..self.pos])
    }
}

/// The string a body value is edited as (`String(value ?? '')`).
pub fn body_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// `editableBody`: valid JSON is shown formatted, anything else verbatim.
pub fn editable_body(value: Option<&Value>) -> String {
    let original = body_text(value);
    let prepared = prepare_json(&original);
    if prepared.is_json {
        prepared.text
    } else {
        original
    }
}

/// `resolvedBody`: an untouched (only re-formatted) draft sends the original bytes back.
pub fn resolved_body(draft: &str, original: Option<&Value>) -> Value {
    if draft == editable_body(original) {
        original.cloned().unwrap_or(Value::String(String::new()))
    } else {
        Value::String(draft.to_string())
    }
}

/// Error shown when the headers textarea is not `[["Name","value"], …]`.
pub const HEADERS_ERROR: &str = "Headers must be JSON pairs of strings: [[\"Name\", \"value\"]].";

/// `JSON.stringify(value.headers ?? [], null, 2)`.
pub fn format_header_pairs(headers: Option<&Value>) -> String {
    let value = headers.cloned().unwrap_or_else(|| Value::Array(Vec::new()));
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "[]".into())
}

/// Parse the headers textarea into name/value pairs.
pub fn parse_header_pairs(text: &str) -> Result<Vec<(String, String)>, String> {
    let value: Value = serde_json::from_str(text).map_err(|_| HEADERS_ERROR.to_string())?;
    let Value::Array(items) = value else {
        return Err(HEADERS_ERROR.into());
    };
    items
        .into_iter()
        .map(|pair| match pair {
            Value::Array(mut parts) if parts.len() == 2 => {
                let value = parts.pop();
                let name = parts.pop();
                match (name, value) {
                    (Some(Value::String(name)), Some(Value::String(value))) => Ok((name, value)),
                    _ => Err(HEADERS_ERROR.to_string()),
                }
            }
            _ => Err(HEADERS_ERROR.to_string()),
        })
        .collect()
}

/// Header pairs back to the engine's JSON shape.
pub fn header_pairs_value(pairs: &[(String, String)]) -> Value {
    Value::Array(
        pairs
            .iter()
            .map(|(name, value)| {
                Value::Array(vec![
                    Value::String(name.clone()),
                    Value::String(value.clone()),
                ])
            })
            .collect(),
    )
}

/// Format ordered header `(name, value)` pairs as pretty-printed JSON (`[["Name", "value"]]`),
/// matching [`format_header_pairs`] byte-for-byte while preserving duplicates and order.
pub fn serialize_header_pairs(pairs: &[(String, String)]) -> String {
    serde_json::to_string_pretty(&header_pairs_value(pairs)).unwrap_or_else(|_| "[]".into())
}

/// True when `text` parses as the exact same ordered `(name, value)` pairs as `pairs`.
pub fn header_pairs_equal_json(text: &str, pairs: &[(String, String)]) -> bool {
    parse_header_pairs(text).as_deref() == Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prepare_json_keeps_number_lexemes() {
        let out =
            prepare_json(r#"{"big":12345678901234567890,"exp":1E400,"a":[1,{"b":null}],"e":{}}"#);
        assert!(out.is_json);
        assert_eq!(
            out.text,
            "{\n  \"big\": 12345678901234567890,\n  \"exp\": 1E400,\n  \"a\": [\n    1,\n    {\n      \"b\": null\n    }\n  ],\n  \"e\": {}\n}"
        );
    }

    #[test]
    fn prepare_json_handles_escaped_quotes_and_invalid() {
        let out = prepare_json(r#"["a\"b:,{", true]"#);
        assert_eq!(out.text, "[\n  \"a\\\"b:,{\",\n  true\n]");
        let bad = prepare_json("{nope");
        assert_eq!(
            bad,
            PreparedJson {
                text: "{nope".into(),
                is_json: false
            }
        );
        assert_eq!(prepare_json("").text, "No body");
    }

    #[test]
    fn editable_and_resolved_body_round_trip_original_bytes() {
        let original = json!("{\"a\":1}");
        let editable = editable_body(Some(&original));
        assert_eq!(editable, "{\n  \"a\": 1\n}");
        assert_eq!(resolved_body(&editable, Some(&original)), original);
        assert_eq!(
            resolved_body("{\"a\":2}", Some(&original)),
            json!("{\"a\":2}")
        );
        assert_eq!(editable_body(None), "");
        assert_eq!(editable_body(Some(&json!("plain"))), "plain");
    }

    #[test]
    fn header_pairs_parse_and_format() {
        let headers = json!([["Accept", "*/*"]]);
        let text = format_header_pairs(Some(&headers));
        assert_eq!(text, "[\n  [\n    \"Accept\",\n    \"*/*\"\n  ]\n]");
        assert_eq!(
            parse_header_pairs(&text).unwrap(),
            vec![("Accept".into(), "*/*".into())]
        );
        assert_eq!(format_header_pairs(None), "[]");
        assert!(parse_header_pairs("[[\"a\"]]").is_err());
        assert!(parse_header_pairs("[[\"a\", 1]]").is_err());
        assert!(parse_header_pairs("{}").is_err());
        assert_eq!(
            header_pairs_value(&[("a".into(), "b".into())]),
            json!([["a", "b"]])
        );
    }

    #[test]
    fn inspect_json_body_classifies_empty_valid_invalid_and_plain() {
        assert_eq!(inspect_json_body("   "), JsonBodyStatus::Empty);
        assert_eq!(inspect_json_body(r#"{"a": 1}"#), JsonBodyStatus::ValidJson);
        assert_eq!(inspect_json_body("hello world"), JsonBodyStatus::PlainText);
        match inspect_json_body("{\n  \"a\": \n}") {
            JsonBodyStatus::InvalidJson(pos) => assert!(pos.contains("Line"), "{pos}"),
            other => panic!("expected InvalidJson, got {other:?}"),
        }
    }

    #[test]
    fn header_pairs_round_trip_preserves_duplicates_and_order() {
        let pairs = vec![
            ("Set-Cookie".to_string(), "a=1; Path=/".to_string()),
            ("X-Trace".to_string(), "first".to_string()),
            ("Set-Cookie".to_string(), "b=2; HttpOnly".to_string()),
            ("X-Trace".to_string(), "second".to_string()),
            ("Set-Cookie".to_string(), "a=1; Path=/".to_string()),
        ];
        let json_text = serialize_header_pairs(&pairs);
        assert_eq!(parse_header_pairs(&json_text).unwrap(), pairs);
        assert_eq!(
            json_text,
            format_header_pairs(Some(&header_pairs_value(&pairs)))
        );
    }

    #[test]
    fn header_pairs_round_trip_preserves_empty_values_and_names() {
        let empty_list: Vec<(String, String)> = Vec::new();
        assert_eq!(serialize_header_pairs(&empty_list), "[]");
        assert_eq!(parse_header_pairs("[]").unwrap(), empty_list);

        let pairs = vec![
            ("X-Empty-Value".to_string(), String::new()),
            (String::new(), "orphan-value".to_string()),
            (String::new(), String::new()),
        ];
        let json_text = serialize_header_pairs(&pairs);
        assert_eq!(parse_header_pairs(&json_text).unwrap(), pairs);
    }

    #[test]
    fn header_pairs_round_trip_preserves_unicode_and_json_escapes() {
        let pairs = vec![
            ("X-Greeting".to_string(), "café crème 🚀".to_string()),
            ("X-日本語".to_string(), "テスト値".to_string()),
            (
                "X-Escaped".to_string(),
                "quote \" slash \\ line\nbreak\ttab".to_string(),
            ),
        ];
        let json_text = serialize_header_pairs(&pairs);
        assert_eq!(parse_header_pairs(&json_text).unwrap(), pairs);
    }

    #[test]
    fn header_pairs_rejects_invalid_json_and_compares_equality() {
        for bad in [
            "",
            "   ",
            "{}",
            "[[1, \"v\"]]",
            "[[\"only-name\"]]",
            "[[\"a\", \"b\", \"c\"]]",
        ] {
            assert_eq!(parse_header_pairs(bad), Err(HEADERS_ERROR.to_string()));
            assert!(!header_pairs_equal_json(bad, &[]));
        }

        let pairs = vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Accept".to_string(), "text/plain".to_string()),
        ];
        assert!(header_pairs_equal_json(
            "[[\"Accept\",\"application/json\"],[\"Accept\",\"text/plain\"]]",
            &pairs
        ));
        assert!(!header_pairs_equal_json(
            "[[\"Accept\",\"text/plain\"],[\"Accept\",\"application/json\"]]",
            &pairs
        ));
    }
}
