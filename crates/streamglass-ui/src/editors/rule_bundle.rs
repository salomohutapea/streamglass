//! Shared `.sgrules` bundle serialization and `.sgrules` / `.json` file reading.

use std::path::PathBuf;

use serde_json::Value;
use streamglass_core::{MAX_RULE_BUNDLE_BYTES, MAX_RULE_BUNDLE_FILES, Rule, build_rule_bundle};

use crate::bridge::RuleKind;

/// Cross-window notice queued when rules of a given kind are imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleImportNotice {
    pub id: u64,
    pub count: usize,
}

/// Human-readable confirmation text shown in the destination rule editor window.
pub fn imported_rule_notice(kind: RuleKind, count: usize) -> String {
    let noun = if kind == RuleKind::Scripts {
        "script"
    } else {
        "breakpoint"
    };
    format!(
        "Imported {count} {noun}{} as {}.",
        if count == 1 { "" } else { "s" },
        if count == 1 {
            "a disabled rule"
        } else {
            "disabled rules"
        }
    )
}

/// Serialize selected rules into a `.sgrules` v1 bundle, returning `(suggested_filename, bytes)`.
pub fn serialize_rule_bundle(rules: &[Rule]) -> Result<(String, Vec<u8>), String> {
    let bundle = build_rule_bundle(rules);
    let bytes = serde_json::to_vec_pretty(&bundle).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_RULE_BUNDLE_BYTES {
        return Err("Selection exceeds 16 MiB. Share fewer rules at a time.".into());
    }
    let name = if rules.len() == 1 {
        "streamglass-rule.sgrules".to_string()
    } else {
        "streamglass-rules.sgrules".to_string()
    };
    Ok((name, bytes))
}

/// Read and parse dropped or selected `.sgrules` / `.json` rule bundle files.
pub fn read_rule_bundle_files(paths: &[PathBuf]) -> Result<Vec<Value>, String> {
    if paths.is_empty() {
        return Err("Select at least one rule file.".into());
    }
    if paths.len() > MAX_RULE_BUNDLE_FILES {
        return Err("Drop at most 500 rule files totaling up to 16 MiB.".into());
    }
    let mut total_bytes = 0usize;
    let mut bundles = Vec::with_capacity(paths.len());
    for path in paths {
        let valid_ext = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("sgrules") || ext.eq_ignore_ascii_case("json")
            });
        if !valid_ext {
            return Err("Drop a Streamglass .sgrules or .json file.".into());
        }
        let raw = std::fs::read(path).map_err(|e| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
            format!("Could not read \"{name}\": {e}")
        })?;
        total_bytes = total_bytes.saturating_add(raw.len());
        if total_bytes > MAX_RULE_BUNDLE_BYTES {
            return Err("Drop at most 500 rule files totaling up to 16 MiB.".into());
        }
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let text =
            std::str::from_utf8(&raw).map_err(|_| format!("Invalid JSON in \"{filename}\""))?;
        let parsed: Value =
            serde_json::from_str(text).map_err(|_| format!("Invalid JSON in \"{filename}\""))?;
        bundles.push(parsed);
    }
    Ok(bundles)
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};
    use streamglass_core::{RULE_BUNDLE_FORMAT, RULE_BUNDLE_VERSION};

    use super::*;

    fn sample_rule(id: &str, name: &str, breakpoint: bool, script: Option<&str>) -> Rule {
        let mut extra = Map::new();
        extra.insert("name".into(), json!(name));
        Rule {
            id: id.into(),
            pattern: "*example.com/*".into(),
            method: "GET".into(),
            stages: vec!["request".into()],
            script: script.map(str::to_string),
            breakpoint: Some(breakpoint),
            enabled: Some(true),
            order: Some(1.0),
            folder_id: None,
            extra,
        }
    }

    #[test]
    fn notice_singular_and_plural() {
        assert_eq!(
            imported_rule_notice(RuleKind::Breakpoints, 1),
            "Imported 1 breakpoint as a disabled rule."
        );
        assert_eq!(
            imported_rule_notice(RuleKind::Breakpoints, 2),
            "Imported 2 breakpoints as disabled rules."
        );
        assert_eq!(
            imported_rule_notice(RuleKind::Scripts, 1),
            "Imported 1 script as a disabled rule."
        );
        assert_eq!(
            imported_rule_notice(RuleKind::Scripts, 3),
            "Imported 3 scripts as disabled rules."
        );
    }

    #[test]
    fn serialize_rule_bundle_single_multiple_and_cap() {
        let r1 = sample_rule("r1", "Auth pause", true, None);
        let r2 = sample_rule(
            "r2",
            "Inject",
            false,
            Some("async function onRequest(c,u,r){return r;}"),
        );
        let (name1, bytes1) = serialize_rule_bundle(std::slice::from_ref(&r1)).unwrap();
        assert_eq!(name1, "streamglass-rule.sgrules");
        let parsed: Value = serde_json::from_slice(&bytes1).unwrap();
        assert_eq!(parsed["format"], RULE_BUNDLE_FORMAT);
        assert_eq!(parsed["version"], RULE_BUNDLE_VERSION);
        assert_eq!(parsed["rules"][0]["name"], "Auth pause");

        let (name2, _) = serialize_rule_bundle(&[r1, r2]).unwrap();
        assert_eq!(name2, "streamglass-rules.sgrules");

        let huge = "x".repeat(MAX_RULE_BUNDLE_BYTES);
        let big = sample_rule("big", "Huge", false, Some(&huge));
        let err = serialize_rule_bundle(&[big]).unwrap_err();
        assert!(err.contains("16 MiB"), "{err}");
    }

    #[test]
    fn read_rule_bundle_files_validates_extension_json_and_limits() {
        let dir = std::env::temp_dir().join(format!(
            "streamglass-rule-bundle-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        assert!(
            read_rule_bundle_files(&[])
                .unwrap_err()
                .contains("Select at least one")
        );

        let sgrules = dir.join("one.sgrules");
        std::fs::write(
            &sgrules,
            br#"{"format":"streamglass-rules","version":1,"rules":[{"pattern":"*"}]}"#,
        )
        .unwrap();
        let json_upper = dir.join("TWO.JSON");
        std::fs::write(
            &json_upper,
            br#"{"format":"streamglass-rules","version":1,"rules":[{"pattern":"*"}]}"#,
        )
        .unwrap();
        let loaded = read_rule_bundle_files(&[sgrules.clone(), json_upper]).unwrap();
        assert_eq!(loaded.len(), 2);

        let txt = dir.join("bad.txt");
        std::fs::write(&txt, b"{}").unwrap();
        assert!(
            read_rule_bundle_files(&[txt])
                .unwrap_err()
                .contains(".sgrules or .json")
        );

        let broken = dir.join("broken.sgrules");
        std::fs::write(&broken, b"{not json").unwrap();
        let err = read_rule_bundle_files(&[broken]).unwrap_err();
        assert!(err.contains("Invalid JSON in \"broken.sgrules\""), "{err}");

        let many: Vec<PathBuf> = vec![sgrules; MAX_RULE_BUNDLE_FILES + 1];
        assert!(read_rule_bundle_files(&many).unwrap_err().contains("500"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
