//! Renders every section for iPhone and Android, light and dark, at a small and a large
//! window, with the device tools on and off, and compares each with its committed layout
//! fingerprint. A shifted card, uneven padding or a mismatched button changes the
//! fingerprint and fails this test.
//!
//! Refresh after an intended design change:
//! `SG_SNAPSHOT_UPDATE=1 cargo test -p streamglass-ui --features screenshot-harness --test section_snapshots`

use std::path::{Path, PathBuf};
use std::process::Command;

fn harness() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../../target"));
    target.join("debug/examples/screenshot_harness")
}

#[test]
fn every_section_matches_its_committed_layout() {
    let harness = harness();
    assert!(
        harness.exists(),
        "build the harness first: {}",
        harness.display()
    );
    let goldens = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots");
    let out = std::env::temp_dir().join("streamglass-section-snapshots");
    let output = Command::new(&harness)
        .arg(&out)
        .arg("snap-")
        .env("SG_SNAPSHOT_DIR", &goldens)
        .output()
        .expect("harness starts");
    let log = String::from_utf8_lossy(&output.stdout).to_string()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "layout changed:\n{log}");
    assert!(
        log.contains("100 screenshots, 0 failures"),
        "unexpected run:\n{log}"
    );
}
