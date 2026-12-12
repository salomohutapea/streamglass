//! What is on a device's screen: the view hierarchy with an accessibility audit, and live
//! frames for mirroring.

use serde::{Deserialize, Serialize};

use crate::runner::{BoxFuture, PlatformError};

pub const MAX_VIEW_NODES: usize = 2000;
pub const MAX_VIEW_DEPTH: usize = 48;
const MAX_TEXT_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewNode {
    /// Accessibility role on iOS, widget class on Android.
    pub role: String,
    pub label: Option<String>,
    pub value: Option<String>,
    pub identifier: Option<String>,
    /// In points on iOS and pixels on Android; see [`ViewTree::points_per_unit`].
    pub frame: Rect,
    pub interactive: bool,
    pub children: Vec<ViewNode>,
}

impl ViewNode {
    /// Title for tree rows: the label, else value, else identifier, else the role.
    #[must_use]
    pub fn title(&self) -> &str {
        self.label
            .as_deref()
            .or(self.value.as_deref())
            .or(self.identifier.as_deref())
            .unwrap_or(&self.role)
    }

    #[must_use]
    pub fn count(&self) -> usize {
        1 + self.children.iter().map(Self::count).sum::<usize>()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum IssueKind {
    MissingLabel,
    SmallTarget,
}

impl IssueKind {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::MissingLabel => "No accessibility label",
            Self::SmallTarget => "Touch target too small",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccessibilityIssue {
    pub kind: IssueKind,
    /// Child indexes from the root to the element.
    pub path: Vec<usize>,
    pub role: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewTree {
    pub root: ViewNode,
    /// Frame units per point (iOS) or per density-independent pixel (Android).
    pub points_per_unit: f64,
    /// Smallest comfortable touch target in points or dp.
    pub min_target: f64,
    pub truncated: bool,
    pub issues: Vec<AccessibilityIssue>,
    /// How to read the sizes, when a platform needs it.
    pub note: Option<String>,
}

impl ViewTree {
    /// Tree with its audit filled in.
    #[must_use]
    pub fn audited(root: ViewNode, points_per_unit: f64, min_target: f64, truncated: bool) -> Self {
        let mut tree = Self {
            root,
            points_per_unit: if points_per_unit > 0.0 {
                points_per_unit
            } else {
                1.0
            },
            min_target,
            truncated,
            issues: Vec::new(),
            note: None,
        };
        tree.issues = audit(&tree);
        tree
    }

    #[must_use]
    pub fn node(&self, path: &[usize]) -> Option<&ViewNode> {
        path.iter()
            .try_fold(&self.root, |node, &i| node.children.get(i))
    }
}

/// Interactive elements a screen reader cannot name, and touch targets under the minimum.
#[must_use]
pub fn audit(tree: &ViewTree) -> Vec<AccessibilityIssue> {
    fn walk(
        node: &ViewNode,
        path: &mut Vec<usize>,
        tree: &ViewTree,
        out: &mut Vec<AccessibilityIssue>,
    ) {
        if node.interactive {
            let named = [&node.label, &node.value]
                .into_iter()
                .any(|t| t.as_deref().is_some_and(|t| !t.trim().is_empty()));
            if !named {
                out.push(AccessibilityIssue {
                    kind: IssueKind::MissingLabel,
                    path: path.clone(),
                    role: node.role.clone(),
                    detail: format!("{} has nothing for a screen reader to say", node.role),
                });
            }
            let w = node.frame.width / tree.points_per_unit;
            let h = node.frame.height / tree.points_per_unit;
            if !node.frame.is_empty() && (w < tree.min_target || h < tree.min_target) {
                out.push(AccessibilityIssue {
                    kind: IssueKind::SmallTarget,
                    path: path.clone(),
                    role: node.role.clone(),
                    detail: format!(
                        "{} is {:.0}×{:.0}, under {:.0}×{:.0}",
                        node.title(),
                        w,
                        h,
                        tree.min_target,
                        tree.min_target
                    ),
                });
            }
        }
        for (i, child) in node.children.iter().enumerate() {
            path.push(i);
            walk(child, path, tree, out);
            path.pop();
        }
    }
    let mut out = Vec::new();
    walk(&tree.root, &mut Vec::new(), tree, &mut out);
    out
}

/// Trim and clip text read from a device; empty becomes `None`.
#[must_use]
pub fn clean_text(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    Some(if value.chars().count() > MAX_TEXT_CHARS {
        let mut clipped: String = value.chars().take(MAX_TEXT_CHARS).collect();
        clipped.push('…');
        clipped
    } else {
        value.to_string()
    })
}

/// A device family whose on-screen views can be read.
pub trait ViewInspector: Send + Sync {
    fn view_tree<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<ViewTree, PlatformError>>;
}

/// A device family that can capture its screen as PNG frames for mirroring; frames stay in
/// memory so watching a screen writes nothing to disk.
pub trait ScreenMirror: Send + Sync {
    fn capture_frame<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u8>, PlatformError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(role: &str, label: Option<&str>, w: f64, interactive: bool) -> ViewNode {
        ViewNode {
            role: role.into(),
            label: label.map(Into::into),
            frame: Rect {
                x: 0.0,
                y: 0.0,
                width: w,
                height: w,
            },
            interactive,
            ..ViewNode::default()
        }
    }

    #[test]
    fn audit_flags_unlabelled_and_small_targets() {
        let root = ViewNode {
            role: "Window".into(),
            children: vec![
                node("Button", Some("Pay"), 88.0, true),
                node("Button", None, 88.0, true),
                node("Button", Some("x"), 40.0, true),
                node("StaticText", None, 10.0, false),
            ],
            ..ViewNode::default()
        };
        let tree = ViewTree::audited(root, 2.0, 44.0, false);
        let kinds: Vec<_> = tree
            .issues
            .iter()
            .map(|i| (i.kind, i.path.clone()))
            .collect();
        assert_eq!(
            kinds,
            vec![
                (IssueKind::MissingLabel, vec![1]),
                (IssueKind::SmallTarget, vec![2]),
            ]
        );
        assert_eq!(tree.node(&[2]).unwrap().title(), "x");
        assert_eq!(tree.root.count(), 5);
    }

    #[test]
    fn clean_text_trims_and_clips() {
        assert_eq!(clean_text(Some("  ")), None);
        assert_eq!(clean_text(Some(" Pay ")).as_deref(), Some("Pay"));
        assert_eq!(
            clean_text(Some(&"a".repeat(400))).unwrap().chars().count(),
            301
        );
    }
}
