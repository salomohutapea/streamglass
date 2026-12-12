//! Action labels, placeholders and status text must not end with an ellipsis.

use std::fs;
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("readable source directory") {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// True when a string literal on this line ends with an ellipsis after a word or closing
/// character. A literal that is only the ellipsis glyph is a truncation marker, not a label.
fn ends_with_ellipsis(line: &str) -> bool {
    if line.trim_start().starts_with("//") {
        return false;
    }
    ["…\"", "...\""].iter().any(|ending| {
        line.match_indices(ending).any(|(at, _)| {
            line[..at]
                .chars()
                .next_back()
                .is_some_and(|previous| previous != '"' && previous != '\'')
        })
    })
}

#[test]
fn no_user_facing_label_ends_with_an_ellipsis() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(!files.is_empty());
    let offenders: Vec<String> = files
        .iter()
        .flat_map(|file| {
            let text = fs::read_to_string(file).expect("readable source file");
            text.lines()
                .enumerate()
                .filter(|(_, line)| ends_with_ellipsis(line))
                .map(|(index, line)| format!("{}:{}: {}", file.display(), index + 1, line.trim()))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "labels end with an ellipsis:\n{}",
        offenders.join("\n")
    );
}

#[test]
fn detector_flags_labels_and_ignores_the_glyph_marker() {
    assert!(ends_with_ellipsis(r#"item("Settings…", Open)"#));
    assert!(ends_with_ellipsis(r#"label("Loading...")"#));
    assert!(!ends_with_ellipsis(r#"_ => "…".to_string(),"#));
    assert!(!ends_with_ellipsis(r#"// "Settings…""#));
    assert!(!ends_with_ellipsis(r#"item("Settings", Open)"#));
}
