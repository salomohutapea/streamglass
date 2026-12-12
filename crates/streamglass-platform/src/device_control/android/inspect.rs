//! Android views through `uiautomator dump`, and mirror frames through `screencap`.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use super::super::inspect::{
    MAX_VIEW_DEPTH, MAX_VIEW_NODES, Rect, ScreenMirror, ViewInspector, ViewNode, ViewTree,
    clean_text,
};
use super::{AndroidDriver, MAX_SCREENSHOT_BYTES, QUICK};
use crate::runner::{BoxFuture, PlatformError};

const REMOTE_DUMP: &str = "/sdcard/streamglass-window.xml";
const MIN_TARGET_DP: f64 = 48.0;

static BOUNDS_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[(-?\d+),(-?\d+)\]\[(-?\d+),(-?\d+)\]$").expect("valid bounds regex")
});
static DENSITY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(Physical|Override) density: (\d+)").expect("valid density regex")
});

fn bounds(value: Option<&str>) -> Rect {
    value
        .and_then(|v| BOUNDS_RE.captures(v))
        .map(|c| {
            let n = |i: usize| c[i].parse::<f64>().unwrap_or(0.0);
            Rect {
                x: n(1),
                y: n(2),
                width: n(3) - n(1),
                height: n(4) - n(2),
            }
        })
        .unwrap_or_default()
}

/// Display density in dpi; an override wins over the physical value.
pub(super) fn parse_density(out: &str) -> f64 {
    let mut physical = None;
    let mut over = None;
    for caps in DENSITY_RE.captures_iter(out) {
        let value = caps[2].parse::<f64>().ok();
        if &caps[1] == "Override" {
            over = value;
        } else {
            physical = value;
        }
    }
    over.or(physical).unwrap_or(160.0)
}

pub(super) fn parse_dump(xml: &str, density: f64) -> Result<ViewTree, PlatformError> {
    let start = xml
        .find("<?xml")
        .or_else(|| xml.find("<hierarchy"))
        .ok_or_else(|| {
            PlatformError::Command("The device did not return its window layout".to_string())
        })?;
    let end = xml
        .rfind("</hierarchy>")
        .map_or(xml.len(), |i| i + "</hierarchy>".len());
    let doc = roxmltree::Document::parse(&xml[start..end])
        .map_err(|e| PlatformError::Command(format!("Window layout: {e}")))?;
    let mut count = 0;
    let mut truncated = false;
    fn convert(
        node: roxmltree::Node<'_, '_>,
        depth: usize,
        count: &mut usize,
        truncated: &mut bool,
    ) -> ViewNode {
        let attr = |name| node.attribute(name);
        let class = attr("class").unwrap_or("View");
        let flag = |name| attr(name) == Some("true");
        let checkable = flag("checkable");
        let mut children = Vec::new();
        if depth < MAX_VIEW_DEPTH {
            for child in node.children().filter(|c| c.has_tag_name("node")) {
                if *count >= MAX_VIEW_NODES {
                    *truncated = true;
                    break;
                }
                *count += 1;
                children.push(convert(child, depth + 1, count, truncated));
            }
        } else if node.children().any(|c| c.has_tag_name("node")) {
            *truncated = true;
        }
        ViewNode {
            role: class.rsplit('.').next().unwrap_or(class).to_string(),
            label: clean_text(attr("content-desc")).or_else(|| clean_text(attr("text"))),
            value: checkable.then(|| (if flag("checked") { "on" } else { "off" }).to_string()),
            identifier: clean_text(attr("resource-id")),
            frame: bounds(attr("bounds")),
            interactive: flag("clickable")
                || flag("long-clickable")
                || checkable
                || class.ends_with("EditText"),
            children,
        }
    }
    let root_children = doc
        .root_element()
        .children()
        .filter(|c| c.has_tag_name("node"))
        .map(|c| {
            count += 1;
            convert(c, 1, &mut count, &mut truncated)
        })
        .collect::<Vec<_>>();
    let width = root_children
        .iter()
        .map(|c| c.frame.x + c.frame.width)
        .fold(0.0, f64::max);
    let height = root_children
        .iter()
        .map(|c| c.frame.y + c.frame.height)
        .fold(0.0, f64::max);
    let root = ViewNode {
        role: "Window".to_string(),
        frame: Rect {
            x: 0.0,
            y: 0.0,
            width,
            height,
        },
        children: root_children,
        ..ViewNode::default()
    };
    Ok(ViewTree::audited(
        root,
        density / 160.0,
        MIN_TARGET_DP,
        truncated,
    ))
}

impl ViewInspector for AndroidDriver {
    fn view_tree<'a>(
        &'a self,
        device_id: &'a str,
    ) -> BoxFuture<'a, Result<ViewTree, PlatformError>> {
        Box::pin(async move {
            let (serial, _) = self.serial(device_id).await?;
            let dumped = self
                .shell(
                    &serial,
                    &format!("uiautomator dump {REMOTE_DUMP}"),
                    Duration::from_secs(60),
                )
                .await?;
            if dumped.contains("ERROR") {
                return Err(PlatformError::Command(
                    "The screen is changing too fast to read; try again when it settles"
                        .to_string(),
                ));
            }
            let xml = self
                .shell(&serial, &format!("cat {REMOTE_DUMP}"), QUICK)
                .await;
            let _ = self
                .shell(&serial, &format!("rm -f {REMOTE_DUMP}"), QUICK)
                .await;
            let density = parse_density(
                &self
                    .shell(&serial, "wm density", QUICK)
                    .await
                    .unwrap_or_default(),
            );
            parse_dump(&xml?, density)
        })
    }
}

impl ScreenMirror for AndroidDriver {
    fn capture_frame<'a>(
        &'a self,
        device_id: &'a str,
        target: &'a Path,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(async move {
            let (serial, _) = self.serial(device_id).await?;
            let png = self
                .bytes(
                    &serial,
                    &["exec-out", "screencap", "-p"],
                    MAX_SCREENSHOT_BYTES,
                    QUICK,
                )
                .await?;
            if !png.starts_with(b"\x89PNG") {
                return Err(PlatformError::Command(
                    "The device did not return a frame".to_string(),
                ));
            }
            std::fs::write(target, png)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_uiautomator_dump_in_dp() {
        let xml = "<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation=\"0\">\
<node index=\"0\" text=\"\" resource-id=\"\" class=\"android.widget.FrameLayout\" content-desc=\"\" checkable=\"false\" checked=\"false\" clickable=\"false\" bounds=\"[0,0][1080,2400]\">\
<node index=\"0\" text=\"Book now\" resource-id=\"com.x:id/book\" class=\"android.widget.Button\" content-desc=\"\" checkable=\"false\" checked=\"false\" clickable=\"true\" bounds=\"[40,2200][1040,2340]\" />\
<node index=\"1\" text=\"\" resource-id=\"com.x:id/close\" class=\"android.widget.ImageButton\" content-desc=\"\" checkable=\"false\" checked=\"false\" clickable=\"true\" bounds=\"[0,0][84,84]\" />\
</node></hierarchy>UI hierchary dumped to: /dev/tty";
        let tree = parse_dump(xml, 420.0).unwrap();
        let book = tree.node(&[0, 0]).unwrap();
        assert_eq!(book.role, "Button");
        assert_eq!(book.label.as_deref(), Some("Book now"));
        assert_eq!(book.frame.height, 140.0);
        assert_eq!(tree.root.frame.width, 1080.0);
        let kinds: Vec<_> = tree.issues.iter().map(|i| i.kind).collect();
        assert_eq!(
            kinds,
            vec![
                super::super::super::IssueKind::MissingLabel,
                super::super::super::IssueKind::SmallTarget
            ]
        );
        assert_eq!(
            parse_density("Physical density: 420\nOverride density: 480"),
            480.0
        );
        assert_eq!(parse_density("Physical density: 420"), 420.0);
    }
}
