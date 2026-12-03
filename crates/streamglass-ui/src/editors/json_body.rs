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
}
