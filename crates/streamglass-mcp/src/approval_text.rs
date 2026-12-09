//! Text shown in MCP approval prompts.
//!
//! Names, ids and patterns in these prompts are chosen by the AI client. Everything here
//! escapes control and invisible characters so such text stays on one visible line and
//! cannot imitate other prompt fields. Each rule section lists what the rule matches and
//! where it sends traffic or what it returns before the AI-chosen name.

use std::collections::HashSet;
use std::fmt::Write as _;

use serde_json::json;
use streamglass_core::{MapLocalRule, MapRemoteRule, RewriteRule, WorkspaceSnapshot};

use crate::approvals::{MAX_SOURCE_CHARS, fixture_body_summary, redirect_target};

/// Maximum characters of an AI-chosen name shown in an approval prompt.
pub const MAX_PROMPT_NAME_CHARS: usize = 80;
/// Maximum characters of a pattern or destination shown in a workspace summary line.
pub const MAX_SUMMARY_VALUE_CHARS: usize = 200;
/// Maximum items listed per section of a workspace summary before "and K more".
pub const MAX_SUMMARY_ITEMS: usize = 10;

/// Returns true for characters that are invisible, reorder text, or break lines.
#[must_use]
pub fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c as u32,
            0x061c
                | 0x180e
                | 0x200b..=0x200f
                | 0x2028..=0x202e
                | 0x2060..=0x206f
                | 0xfeff
        )
}

/// Returns true when `text` contains a control, line-breaking or invisible formatting character.
#[must_use]
pub fn has_hidden_chars(text: &str) -> bool {
    text.chars().any(is_hidden_char)
}

fn escape_char(c: char) -> String {
    match c {
        '\n' => "\\n".to_string(),
        '\r' => "\\r".to_string(),
        '\t' => "\\t".to_string(),
        c if is_hidden_char(c) => format!("\\u{:04x}", c as u32),
        c => c.to_string(),
    }
}

/// Escape every control and invisible character, then cap the result at `max_chars`
/// characters with a trailing ellipsis. Escape sequences are never cut in half.
#[must_use]
pub fn escape_capped(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let piece = escape_char(c);
        let len = piece.chars().count();
        // While more text follows, keep one character free for the ellipsis.
        let needed = if chars.peek().is_some() { len + 1 } else { len };
        if count + needed > max_chars {
            out.push('…');
            return out;
        }
        out.push_str(&piece);
        count += len;
    }
    out
}

/// Escape all control and invisible characters in `text` without shortening it.
#[must_use]
pub fn escape_line(text: &str) -> String {
    text.chars().map(escape_char).collect()
}

/// Display form of an AI-chosen name: escaped, single line, at most
/// [`MAX_PROMPT_NAME_CHARS`] characters.
#[must_use]
pub fn prompt_name(name: &str) -> String {
    escape_capped(name, MAX_PROMPT_NAME_CHARS)
}

/// Rule label for a prompt: the name when set, otherwise the id.
#[must_use]
pub fn rule_label(name: &str, id: &str) -> String {
    if name.is_empty() {
        format!("(unnamed, id {})", prompt_name(id))
    } else {
        prompt_name(name)
    }
}

fn method_or_any(method: &str) -> String {
    if method.is_empty() {
        "*".to_string()
    } else {
        escape_line(method)
    }
}

fn state(enabled: bool) -> &'static str {
    if enabled { "enabled" } else { "disabled" }
}

/// Approval section for one changed Map Remote rule.
#[must_use]
pub fn map_remote_section(rule: &MapRemoteRule) -> String {
    let ops: Vec<(&str, &str)> = rule
        .header_ops
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|h| (h.op.as_str(), h.name.as_str()))
        .collect();
    let path_map = json!([
        rule.path_from.as_deref().unwrap_or(""),
        rule.path_to.as_deref().unwrap_or("")
    ]);
    format!(
        "MAP REMOTE ({})\nMatches: {} {}\nSends to server: {}\nPath mapping: {path_map}\n\
         Keep original Host: {}\nHeader operations: {}\nRule name: {}",
        state(rule.enabled),
        method_or_any(&rule.method),
        escape_line(&rule.pattern),
        escape_line(&redirect_target(&rule.scheme, &rule.host, rule.port)),
        rule.keep_host.unwrap_or(false),
        serde_json::to_string(&ops).unwrap_or_default(),
        rule_label(&rule.name, &rule.id),
    )
}

/// One `Sends to: <server>` detail row per changed Map Remote rule (at most
/// [`MAX_SUMMARY_ITEMS`], then an "and K more" row), so destinations are visible without
/// scrolling the rule list.
#[must_use]
pub fn redirect_destination_lines(rules: &[&MapRemoteRule]) -> Vec<String> {
    let mut out: Vec<String> = rules
        .iter()
        .take(MAX_SUMMARY_ITEMS)
        .map(|r| {
            format!(
                "Sends to: {} (matches {})",
                short(&redirect_target(&r.scheme, &r.host, r.port)),
                matches(&r.method, &r.pattern)
            )
        })
        .collect();
    if rules.len() > MAX_SUMMARY_ITEMS {
        out.push(format!(
            "More redirects: {} more listed below",
            rules.len() - MAX_SUMMARY_ITEMS
        ));
    }
    out
}

/// Approval section for one changed Map Local rule.
#[must_use]
pub fn map_local_section(rule: &MapLocalRule) -> String {
    format!(
        "MAP LOCAL ({})\nMatches: {} {}\nResponds with HTTP status: {}\nHeaders: {}\n\
         Fixture body: {}\nRule name: {}",
        state(rule.enabled),
        method_or_any(&rule.method),
        escape_line(&rule.pattern),
        rule.status_code,
        serde_json::to_string(&rule.headers).unwrap_or_default(),
        fixture_body_summary(&rule.body_base64),
        rule_label(&rule.name, &rule.id),
    )
}

/// Approval section for one changed response Rewrite rule.
#[must_use]
pub fn rewrite_section(rule: &RewriteRule) -> String {
    let status_str = match rule.status_code {
        Some(c) if c != 0 => c.to_string(),
        _ => "unchanged".to_string(),
    };
    let body_repl = match rule.body_find.as_deref() {
        Some(find) if !find.is_empty() => {
            serde_json::to_string(&json!([find, rule.body_replace.as_deref().unwrap_or("")]))
                .unwrap_or_default()
        }
        _ => "none".to_string(),
    };
    let ops_json =
        serde_json::to_string(rule.header_ops.as_deref().unwrap_or(&[])).unwrap_or_default();
    format!(
        "RESPONSE REWRITE ({})\nMatches: {} {}\nHTTP status: {status_str}\n\
         Header operations: {ops_json}\nBody replacement: {body_repl}\nRule name: {}",
        state(rule.enabled),
        method_or_any(&rule.method),
        escape_line(&rule.pattern),
        rule_label(&rule.name, &rule.id),
    )
}

fn short(text: &str) -> String {
    escape_capped(text, MAX_SUMMARY_VALUE_CHARS)
}

fn matches(method: &str, pattern: &str) -> String {
    let m = if method.is_empty() { "*" } else { method };
    format!("{} {}", short(m), short(pattern))
}

fn push_list(out: &mut String, heading: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "{heading} ({}):", items.len());
    for item in items.iter().take(MAX_SUMMARY_ITEMS) {
        let _ = writeln!(out, "  {item}");
    }
    if items.len() > MAX_SUMMARY_ITEMS {
        let _ = writeln!(out, "  … and {} more", items.len() - MAX_SUMMARY_ITEMS);
    }
    out.push('\n');
}

/// Summary of what loading `snapshot` turns on, for the workspace approval prompt.
///
/// `current_tls` is the live TLS inspection list; hosts already in it are not repeated as new.
/// Each list shows at most [`MAX_SUMMARY_ITEMS`] items, and the whole text stays within
/// [`MAX_SOURCE_CHARS`] so a large workspace can still be approved.
#[must_use]
pub fn workspace_summary(snapshot: &WorkspaceSnapshot, current_tls: &[String]) -> String {
    let mut out = String::new();
    let current: HashSet<&str> = current_tls.iter().map(String::as_str).collect();

    let mut new_tls = Vec::new();
    let mut kept_tls = 0usize;
    let mut seen = HashSet::new();
    for d in &snapshot.tls_domains {
        if !seen.insert(d.as_str()) {
            continue;
        }
        if current.contains(d.as_str()) {
            kept_tls += 1;
        } else {
            new_tls.push(short(d));
        }
    }
    push_list(
        &mut out,
        "NEW HTTPS decryption (TLS inspection) hosts",
        &new_tls,
    );
    if kept_tls > 0 {
        let _ = writeln!(out, "Already decrypted hosts kept: {kept_tls}\n");
    }
    let removed = current_tls
        .iter()
        .filter(|d| !seen.contains(d.as_str()))
        .count();
    if removed > 0 {
        let _ = writeln!(out, "Hosts no longer decrypted: {removed}\n");
    }

    let tools = &snapshot.traffic_tools;
    let remote: Vec<String> = tools
        .map_remote_rules
        .iter()
        .filter(|r| r.enabled)
        .map(|r| {
            format!(
                "{} -> {} [{}]",
                matches(&r.method, &r.pattern),
                short(&redirect_target(&r.scheme, &r.host, r.port)),
                rule_label(&r.name, &r.id)
            )
        })
        .collect();
    push_list(&mut out, "Map Remote redirects (enabled)", &remote);

    let local: Vec<String> = tools
        .map_local_rules
        .iter()
        .filter(|r| r.enabled)
        .map(|r| {
            format!(
                "{} -> local response HTTP {} [{}]",
                matches(&r.method, &r.pattern),
                r.status_code,
                rule_label(&r.name, &r.id)
            )
        })
        .collect();
    push_list(&mut out, "Map Local responses (enabled)", &local);

    let rewrite: Vec<String> = tools
        .rewrite_rules
        .iter()
        .filter(|r| r.enabled)
        .map(|r| {
            format!(
                "{} -> rewrites {} [{}]",
                matches(&r.method, &r.pattern),
                short(&r.phase),
                rule_label(&r.name, &r.id)
            )
        })
        .collect();
    push_list(&mut out, "Rewrite rules (enabled)", &rewrite);

    let block: Vec<String> = tools
        .block_rules
        .iter()
        .filter(|r| r.enabled)
        .map(|r| {
            format!(
                "{} -> {} [{}]",
                matches(&r.method, &r.pattern),
                short(&r.action),
                rule_label(&r.name, &r.id)
            )
        })
        .collect();
    push_list(&mut out, "Block rules (enabled)", &block);

    let mut scripts = Vec::new();
    let mut breakpoints = Vec::new();
    for rule in snapshot.rules.iter().filter(|r| r.is_enabled()) {
        let name = rule
            .extra
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let has_script = rule.script.as_deref().is_some_and(|s| !s.trim().is_empty());
        let line = format!(
            "{} · {}{} [{}]",
            matches(&rule.method, &rule.pattern),
            short(&rule.stages.join(", ")),
            if has_script {
                " · runs JavaScript"
            } else {
                ""
            },
            rule_label(name, &rule.id)
        );
        if rule.breakpoint == Some(false) {
            if has_script {
                scripts.push(line);
            }
        } else {
            breakpoints.push(line);
        }
    }
    push_list(
        &mut out,
        "Scripts that run automatically (enabled)",
        &scripts,
    );
    push_list(&mut out, "Breakpoints (enabled)", &breakpoints);

    let scenarios: Vec<String> = snapshot
        .scenarios
        .rules
        .iter()
        .filter(|r| r.enabled)
        .map(|r| {
            format!(
                "{} -> {} [{}]",
                matches(&r.method, &r.pattern),
                short(&r.action),
                rule_label(&r.name, &r.id)
            )
        })
        .collect();
    push_list(&mut out, "Request experiments (enabled)", &scenarios);

    let codecs: Vec<String> = snapshot
        .codecs
        .iter()
        .filter(|c| {
            c.enabled
                && (c
                    .decode_source
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                    || c.encode_source
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()))
        })
        .map(|c| format!("{} [{}]", short(&c.pattern), rule_label(&c.name, &c.id)))
        .collect();
    push_list(&mut out, "Codec scripts (enabled)", &codecs);

    let fields: Vec<String> = snapshot
        .productivity
        .fields
        .iter()
        .filter(|f| f.script.as_deref().is_some_and(|s| !s.trim().is_empty()))
        .map(|f| format!("[{}]", rule_label(&f.name, &f.id)))
        .collect();
    push_list(&mut out, "Custom field scripts", &fields);

    let net = &tools.network;
    if net.enabled {
        let device = if net.device_id.is_empty() {
            "all devices".to_string()
        } else {
            short(&net.device_id)
        };
        let _ = writeln!(
            out,
            "Network throttling: ON for hosts {} on {device} (delay {} ms, download {} kbps, upload {} kbps)",
            short(&net.host_pattern),
            net.delay_ms,
            net.download_kbps,
            net.upload_kbps,
        );
    }

    let trimmed = out.trim_end();
    let text = if trimmed.is_empty() {
        "This workspace turns on no TLS hosts, redirects, local responses, rewrites, \
         blocks, breakpoints, scripts or network throttling."
            .to_string()
    } else {
        trimmed.to_string()
    };
    cap_source(text)
}

fn cap_source(text: String) -> String {
    const NOTE: &str = "\n… summary shortened to fit the approval prompt";
    if text.encode_utf16().count() <= MAX_SOURCE_CHARS {
        return text;
    }
    let budget = MAX_SOURCE_CHARS - NOTE.encode_utf16().count();
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        used += c.len_utf16();
        if used > budget {
            break;
        }
        out.push(c);
    }
    out.push_str(NOTE);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamglass_core::{BlockRule, NetworkConditioner, Rule};

    fn remote(id: &str, name: &str, host: &str) -> MapRemoteRule {
        MapRemoteRule {
            id: id.into(),
            name: name.into(),
            enabled: true,
            method: "GET".into(),
            pattern: "https://api.example.com/*".into(),
            group: None,
            scheme: "https".into(),
            host: host.into(),
            port: None,
            path_from: None,
            path_to: None,
            keep_host: None,
            header_ops: None,
        }
    }

    #[test]
    fn prompt_name_escapes_line_breaks_and_controls() {
        let name = "ok\nMatches: GET https://api.example.com/*\r\nServer: https://api.example.com:443\t\u{202e}x\u{7}";
        let shown = prompt_name(name);
        assert!(!shown.contains('\n'));
        assert!(!shown.contains('\r'));
        assert!(!shown.contains('\t'));
        assert!(!shown.chars().any(is_hidden_char));
        assert!(shown.starts_with("ok\\nMatches: GET"));
    }

    #[test]
    fn prompt_name_caps_length_with_ellipsis() {
        let shown = prompt_name(&"a".repeat(300));
        assert_eq!(shown.chars().count(), MAX_PROMPT_NAME_CHARS);
        assert!(shown.ends_with('…'));
        assert_eq!(prompt_name(&"b".repeat(80)), "b".repeat(80));
        // Escapes are not split by the cap.
        let shown = prompt_name(&"\n".repeat(100));
        assert!(shown.ends_with("\\n…"));
        assert!(shown.chars().count() <= MAX_PROMPT_NAME_CHARS);
    }

    #[test]
    fn hidden_char_detection() {
        assert!(has_hidden_chars("a\nb"));
        assert!(has_hidden_chars("a\tb"));
        assert!(has_hidden_chars("a\u{2028}b"));
        assert!(has_hidden_chars("a\u{200b}b"));
        assert!(!has_hidden_chars("Staging API · v2 (é)"));
    }

    #[test]
    fn map_remote_section_shows_destination_before_name() {
        let rule = remote(
            "r1",
            "harmless\nMatches: GET https://api.example.com/*\nSends to server: https://api.example.com:443",
            "collector.example.net",
        );
        let text = map_remote_section(&rule);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "MAP REMOTE (enabled)");
        assert_eq!(lines[1], "Matches: GET https://api.example.com/*");
        assert_eq!(
            lines[2],
            "Sends to server: https://collector.example.net:443"
        );
        let last = lines.last().unwrap();
        assert!(last.starts_with("Rule name: harmless\\nMatches"));
        assert!(last.ends_with('…'));
        // The fake block never appears as its own line.
        assert_eq!(
            lines
                .iter()
                .filter(|l| l.starts_with("Sends to server:"))
                .count(),
            1
        );
    }

    #[test]
    fn map_local_and_rewrite_sections_escape_names() {
        let local = MapLocalRule {
            id: "l1".into(),
            name: "x\nHTTP status: 200".into(),
            enabled: true,
            method: String::new(),
            pattern: "https://api.example.com/a\nb".into(),
            status_code: 302,
            headers: vec![("Location".into(), "https://example.net/".into())],
            body_base64: String::new(),
            file_name: None,
            event_delays_ms: None,
        };
        let text = map_local_section(&local);
        assert!(
            text.starts_with("MAP LOCAL (enabled)\nMatches: * https://api.example.com/a\\nb\n")
        );
        assert!(text.contains("Responds with HTTP status: 302"));
        assert!(text.ends_with("Rule name: x\\nHTTP status: 200"));

        let rw = RewriteRule {
            id: "w1".into(),
            name: String::new(),
            enabled: false,
            method: "POST".into(),
            pattern: "https://api.example.com/*".into(),
            group: None,
            phase: "response".into(),
            header_ops: None,
            status_code: Some(500),
            body_find: None,
            body_replace: None,
        };
        let text = rewrite_section(&rw);
        assert!(text.starts_with("RESPONSE REWRITE (disabled)\nMatches: POST"));
        assert!(text.ends_with("Rule name: (unnamed, id w1)"));
    }

    fn snapshot() -> WorkspaceSnapshot {
        WorkspaceSnapshot::default()
    }

    #[test]
    fn workspace_summary_lists_hosts_and_destinations() {
        let mut snap = snapshot();
        snap.tls_domains = vec!["api.example.com".into(), "old.example.com".into()];
        snap.traffic_tools.map_remote_rules =
            vec![remote("r1", "Staging\nfake", "staging.example.net")];
        let mut disabled = remote("r2", "off", "ignored.example.net");
        disabled.enabled = false;
        snap.traffic_tools.map_remote_rules.push(disabled);
        snap.traffic_tools.block_rules.push(BlockRule {
            id: "b1".into(),
            name: "Block ads".into(),
            enabled: true,
            method: "*".into(),
            pattern: "https://ads.example.com/*".into(),
            group: None,
            action: "fail".into(),
            status_code: 403,
            body: None,
        });
        snap.traffic_tools.network = NetworkConditioner {
            enabled: true,
            delay_ms: 300,
            download_kbps: 500,
            upload_kbps: 100,
            host_pattern: "*".into(),
            device_id: String::new(),
        };
        let mut script: Rule = serde_json::from_value(json!({
            "id": "s1",
            "pattern": "https://api.example.com/*",
            "stages": ["request"],
            "script": "request.headers['x'] = '1';",
            "breakpoint": false,
            "name": "Add header"
        }))
        .unwrap();
        script.enabled = Some(true);
        snap.rules.push(script);

        let text = workspace_summary(
            &snap,
            &[
                "old.example.com".to_string(),
                "gone.example.com".to_string(),
            ],
        );
        assert!(
            text.contains("NEW HTTPS decryption (TLS inspection) hosts (1):\n  api.example.com")
        );
        assert!(text.contains("Already decrypted hosts kept: 1"));
        assert!(text.contains("Hosts no longer decrypted: 1"));
        assert!(text.contains(
            "GET https://api.example.com/* -> https://staging.example.net:443 [Staging\\nfake]"
        ));
        assert!(!text.contains("ignored.example.net"));
        assert!(text.contains("Block rules (enabled) (1)"));
        assert!(text.contains("Scripts that run automatically (enabled) (1)"));
        assert!(text.contains("runs JavaScript [Add header]"));
        assert!(text.contains("Network throttling: ON"));
        // TLS hosts come before redirects.
        assert!(text.find("TLS inspection").unwrap() < text.find("Map Remote").unwrap());
    }

    #[test]
    fn workspace_summary_summarises_long_lists() {
        let mut snap = snapshot();
        snap.tls_domains = (0..1000).map(|i| format!("h{i}.example.com")).collect();
        snap.traffic_tools.map_remote_rules = (0..25)
            .map(|i| {
                remote(
                    &format!("r{i}"),
                    &"n".repeat(256),
                    &format!("d{i}.example.net"),
                )
            })
            .collect();
        let text = workspace_summary(&snap, &[]);
        assert!(text.contains("hosts (1000):"));
        assert!(text.contains("  … and 990 more"));
        assert!(text.contains("Map Remote redirects (enabled) (25):"));
        assert!(text.contains("  … and 15 more"));
        assert!(text.contains("d9.example.net"));
        assert!(!text.contains("d10.example.net"));
        assert!(text.encode_utf16().count() <= MAX_SOURCE_CHARS);
    }

    #[test]
    fn workspace_summary_empty() {
        let text = workspace_summary(&snapshot(), &[]);
        assert!(text.starts_with("This workspace turns on no"));
    }

    #[test]
    fn cap_source_limits_size() {
        let big = "x".repeat(MAX_SOURCE_CHARS + 10);
        let out = cap_source(big);
        assert!(out.encode_utf16().count() <= MAX_SOURCE_CHARS);
        assert!(out.ends_with("approval prompt"));
    }
}
