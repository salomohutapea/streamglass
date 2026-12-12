//! Simulator views through the Simulator app's accessibility tree, and mirror frames
//! through `simctl io screenshot`.

use std::time::Duration;

use serde::Deserialize;

use super::super::inspect::{
    MAX_VIEW_DEPTH, MAX_VIEW_NODES, Rect, ScreenMirror, ViewInspector, ViewNode, ViewTree,
    clean_text,
};
use super::{QUICK, SimulatorDriver, native, path_arg};
use crate::runner::{self, BoxFuture, PlatformError};

const OSASCRIPT: &str = "/usr/bin/osascript";
const MIN_TARGET_POINTS: f64 = 44.0;
const INTERACTIVE_ROLES: [&str; 14] = [
    "AXButton",
    "AXLink",
    "AXTextField",
    "AXSecureTextField",
    "AXSearchField",
    "AXTextArea",
    "AXCheckBox",
    "AXRadioButton",
    "AXSlider",
    "AXPopUpButton",
    "AXMenuButton",
    "AXComboBox",
    "AXIncrementor",
    "AXSwitch",
];

/// Reads the Simulator window's accessibility tree, one batch of Apple events per parent.
const SCRIPT: &str = r#"
function run(argv) {
  const [name, maxNodes, maxDepth] = [argv[0], Number(argv[1]), Number(argv[2])];
  const proc = Application('System Events').processes.byName('Simulator');
  if (!proc.exists()) throw new Error('Simulator is not running');
  const windows = proc.windows();
  const win = windows.find(w => { const t = w.name() || ''; return t === name || t.startsWith(name + ' '); });
  if (!win) throw new Error('No Simulator window for ' + name);
  let count = 0, truncated = false;
  const safe = f => { try { const v = f(); return v === undefined ? null : v; } catch (e) { return null; } };
  const pick = (arr, i) => (arr && i < arr.length ? arr[i] : null);
  function kids(el, depth) {
    if (depth >= maxDepth) { truncated = true; return []; }
    const els = el.uiElements;
    const roles = safe(() => els.role()) || [];
    if (!roles.length) return [];
    const names = safe(() => els.name()), descs = safe(() => els.description()),
      values = safe(() => els.value()), ids = safe(() => els.attributes.byName('AXIdentifier').value()),
      pos = safe(() => els.position()), size = safe(() => els.size());
    const list = [];
    for (let i = 0; i < roles.length; i++) {
      if (count >= maxNodes) { truncated = true; break; }
      count++;
      const p = pick(pos, i) || [0, 0], s = pick(size, i) || [0, 0], v = pick(values, i);
      list.push({
        role: roles[i], name: pick(names, i), description: pick(descs, i),
        value: (typeof v === 'string' || typeof v === 'number') ? String(v) : null,
        identifier: pick(ids, i), frame: [p[0], p[1], s[0], s[1]],
        children: kids(els[i], depth + 1),
      });
    }
    return list;
  }
  const p = win.position(), s = win.size();
  return JSON.stringify({ origin: [p[0], p[1], s[0], s[1]], children: kids(win, 0), truncated });
}
"#;

#[derive(Deserialize)]
struct RawTree {
    origin: [f64; 4],
    children: Vec<RawNode>,
    truncated: bool,
}

#[derive(Deserialize)]
struct RawNode {
    role: String,
    name: Option<String>,
    description: Option<String>,
    value: Option<String>,
    identifier: Option<String>,
    frame: [f64; 4],
    children: Vec<RawNode>,
}

fn convert(raw: RawNode, origin: (f64, f64)) -> ViewNode {
    let role = raw.role.trim_start_matches("AX").to_string();
    ViewNode {
        interactive: INTERACTIVE_ROLES.contains(&raw.role.as_str()),
        label: clean_text(raw.description.as_deref()).or_else(|| clean_text(raw.name.as_deref())),
        value: clean_text(raw.value.as_deref()),
        identifier: clean_text(raw.identifier.as_deref()),
        frame: Rect {
            x: raw.frame[0] - origin.0,
            y: raw.frame[1] - origin.1,
            width: raw.frame[2],
            height: raw.frame[3],
        },
        children: raw
            .children
            .into_iter()
            .map(|c| convert(c, origin))
            .collect(),
        role,
    }
}

pub(super) fn parse_tree(json: &str) -> Result<ViewTree, PlatformError> {
    let raw: RawTree = serde_json::from_str(json)?;
    let origin = (raw.origin[0], raw.origin[1]);
    let root = ViewNode {
        role: "Window".to_string(),
        frame: Rect {
            x: 0.0,
            y: 0.0,
            width: raw.origin[2],
            height: raw.origin[3],
        },
        children: raw
            .children
            .into_iter()
            .map(|c| convert(c, origin))
            .collect(),
        ..ViewNode::default()
    };
    let mut tree = ViewTree::audited(root, 1.0, MIN_TARGET_POINTS, raw.truncated);
    tree.note = Some(
        "Sizes are in Simulator window points; choose Window > Point Accurate for exact iOS points"
            .to_string(),
    );
    Ok(tree)
}

fn friendly(err: PlatformError) -> PlatformError {
    let text = err.combined_text();
    if text.contains("-1719") || text.contains("-25211") || text.contains("assistive access") {
        PlatformError::Unsupported(
            "Allow Streamglass in System Settings > Privacy & Security > Accessibility to read \
             simulator views"
                .to_string(),
        )
    } else if text.contains("Simulator is not running") || text.contains("No Simulator window") {
        PlatformError::InvalidInput(
            "Open this simulator's window in the Simulator app to read its views".to_string(),
        )
    } else {
        err
    }
}

impl ViewInspector for SimulatorDriver {
    fn view_tree<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<ViewTree, PlatformError>> {
        Box::pin(async move {
            let device = self.booted(device_id).await?;
            let nodes = MAX_VIEW_NODES.to_string();
            let depth = MAX_VIEW_DEPTH.to_string();
            let json = runner::run_trimmed(
                self.runner.as_ref(),
                OSASCRIPT,
                &[
                    "-l",
                    "JavaScript",
                    "-e",
                    SCRIPT,
                    device.name.as_str(),
                    nodes.as_str(),
                    depth.as_str(),
                ],
                Duration::from_secs(90),
            )
            .await
            .map_err(friendly)?;
            parse_tree(&json)
        })
    }
}

impl ScreenMirror for SimulatorDriver {
    fn capture_frame<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u8>, PlatformError>> {
        Box::pin(async move {
            let device = self.known_booted(device_id).await?;
            let file = std::env::temp_dir().join(format!(
                "streamglass-frame-{}.png",
                uuid::Uuid::new_v4().simple()
            ));
            let result = async {
                let target = path_arg(&file)?;
                self.simctl(
                    &["io", native(&device), "screenshot", "--type=png", target],
                    QUICK,
                )
                .await?;
                Ok(tokio::fs::read(&file).await?)
            }
            .await;
            let _ = tokio::fs::remove_file(&file).await;
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulator_tree_is_relative_to_the_window() {
        let json = r#"{"origin":[100,50,400,860],"truncated":false,"children":[
          {"role":"AXGroup","name":null,"description":null,"value":null,"identifier":null,
           "frame":[100,80,400,800],"children":[
             {"role":"AXButton","name":null,"description":"Book","value":null,
              "identifier":"book","frame":[120,700,360,50],"children":[]},
             {"role":"AXButton","name":"","description":"","value":null,"identifier":null,
              "frame":[110,90,30,30],"children":[]}]}]}"#;
        let tree = parse_tree(json).unwrap();
        let book = tree.node(&[0, 0]).unwrap();
        assert_eq!(book.role, "Button");
        assert_eq!(book.label.as_deref(), Some("Book"));
        assert_eq!(book.frame.x, 20.0);
        assert!(book.interactive);
        assert_eq!(tree.issues.len(), 2);
        assert!(tree.note.is_some());
    }
}
