//! Inspect section: a picture of the screen with the elements on it, an accessibility check, and
//! the details of whatever is picked. The view tree is read when asked; the live picture
//! refreshes about once a second while the section is on screen.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _,
    Render, RenderImage, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, Window, div, img,
};
use image::Frame;
use streamglass_platform::device_control::{
    Capability, DeviceSummary, IssueKind, ViewNode, ViewTree,
};

use super::{Gate, SectionPanel, Throttle, Ticker, fetch, gate, gated_page, scroll_page};
use crate::bridge::BridgeError;
use crate::components::signal::{self, SignalButton};
use crate::components::{TooltipText as _, icon};
use crate::shell::ShellSection;
use crate::theme::{
    ActiveStreamglassTheme, Color, PlatformAccent, StreamglassPalette, layout, radii, space,
    typography,
};
use crate::zoom::px;

const LIVE_EVERY: Duration = Duration::from_secs(1);
const SCREEN_WIDTH: f32 = 300.;
const MAX_ROWS: usize = 600;

/// A decoded screen picture ready for the GPU, with its size in pixels.
struct Picture {
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
}

pub struct InspectPanel {
    device: Option<String>,
    tree: Option<ViewTree>,
    tree_error: Option<String>,
    reading_tree: bool,
    picture: Option<Picture>,
    reading_picture: bool,
    live_reads: Throttle,
    live: bool,
    boxes: bool,
    selected: Option<Vec<usize>>,
    ticker: Ticker,
}

impl InspectPanel {
    pub fn new(_: &mut Window, _: &mut Context<Self>) -> Self {
        Self {
            device: None,
            tree: None,
            tree_error: None,
            reading_tree: false,
            picture: None,
            reading_picture: false,
            live_reads: Throttle::default(),
            live: false,
            boxes: true,
            selected: None,
            ticker: Ticker::default(),
        }
    }

    fn reset_for(&mut self, device: &DeviceSummary, cx: &mut App) {
        if self.device.as_deref() == Some(device.id.as_str()) {
            return;
        }
        self.device = Some(device.id.clone());
        self.tree = None;
        self.tree_error = None;
        self.selected = None;
        if let Some(old) = self.picture.take() {
            cx.drop_image(old.image, None);
        }
    }

    fn capture(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.device.clone() else {
            return;
        };
        if !self.reading_tree {
            self.reading_tree = true;
            let device = id.clone();
            fetch(
                cx,
                move |bridge| bridge.device_view_tree(device),
                move |this, result, _| {
                    this.reading_tree = false;
                    if this.device.as_deref() != Some(id.as_str()) {
                        return;
                    }
                    match result {
                        Ok(tree) => {
                            if this
                                .selected
                                .as_ref()
                                .is_some_and(|p| tree.node(p).is_none())
                            {
                                this.selected = None;
                            }
                            this.tree = Some(tree);
                            this.tree_error = None;
                        }
                        Err(error) => this.tree_error = Some(error.to_string()),
                    }
                },
            );
        }
        self.read_picture(cx);
    }

    fn read_picture(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.device.clone() else {
            return;
        };
        if self.reading_picture {
            return;
        }
        self.reading_picture = true;
        let device = id.clone();
        fetch(
            cx,
            move |bridge| {
                let path = bridge.device_frame(device)?;
                decode(&std::fs::read(&path).map_err(|e| BridgeError::Io(e.to_string()))?)
            },
            move |this, result, cx| {
                this.reading_picture = false;
                if this.device.as_deref() != Some(id.as_str()) {
                    return;
                }
                if let Ok((width, height, pixels)) = result {
                    let Some(buffer) = image::RgbaImage::from_raw(width, height, pixels) else {
                        return;
                    };
                    let next = Picture {
                        image: Arc::new(RenderImage::new([Frame::new(buffer)])),
                        width,
                        height,
                    };
                    if let Some(old) = this.picture.replace(next) {
                        cx.drop_image(old.image, None);
                    }
                }
            },
        );
    }

    fn select(&mut self, path: Vec<usize>, cx: &mut Context<Self>) {
        self.selected = (self.selected.as_ref() != Some(&path)).then_some(path);
        cx.notify();
    }

    fn render_screen(
        &self,
        tree: Option<&ViewTree>,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
    ) -> AnyElement {
        let card = signal::card(palette)
            .flex_none()
            .w(px(SCREEN_WIDTH + 2. * layout::CARD_PAD))
            .child(signal::card_header(
                IconName::Smartphone,
                "Screen",
                Some(if self.live {
                    "Live picture".into()
                } else {
                    "Last capture".into()
                }),
                None,
                accent,
                palette,
            ));
        let Some(picture) = &self.picture else {
            return card
                .child(
                    div()
                        .w(px(SCREEN_WIDTH))
                        .h(px(SCREEN_WIDTH * 2.))
                        .rounded(px(radii::CARD))
                        .bg(palette.raised.to_hsla())
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(typography::LABEL))
                        .text_color(palette.muted.to_hsla())
                        .child(if self.reading_picture {
                            "Taking a picture…"
                        } else {
                            "No picture yet"
                        }),
                )
                .into_any_element();
        };
        let height = SCREEN_WIDTH * picture.height as f32 / picture.width.max(1) as f32;
        let mut screen = div()
            .relative()
            .w(px(SCREEN_WIDTH))
            .h(px(height))
            .rounded(px(radii::CARD))
            .overflow_hidden()
            .border_1()
            .border_color(palette.line.to_hsla())
            .child(
                img(picture.image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            );
        if let Some(tree) = tree.filter(|t| !t.root.frame.is_empty()) {
            let scale = SCREEN_WIDTH as f64 / tree.root.frame.width;
            let boxed = |path: &[usize], tone: Color, thick: bool| {
                let node = tree.node(path)?;
                let f = &node.frame;
                Some(
                    div()
                        .absolute()
                        .left(px(((f.x - tree.root.frame.x) * scale) as f32))
                        .top(px(((f.y - tree.root.frame.y) * scale) as f32))
                        .w(px((f.width * scale).max(2.) as f32))
                        .h(px((f.height * scale).max(2.) as f32))
                        .rounded(px(2.))
                        .when_else(thick, |el| el.border_2(), |el| el.border_1())
                        .border_color(tone.to_hsla())
                        .bg(tone.opacity(0.12).to_hsla()),
                )
            };
            if self.boxes {
                for issue in &tree.issues {
                    screen =
                        screen.children(boxed(&issue.path, issue_tone(issue.kind, palette), false));
                }
            }
            if let Some(path) = &self.selected {
                screen = screen.children(boxed(path, accent.accent, true));
            }
        }
        card.child(screen).into_any_element()
    }

    fn render_issues(
        &self,
        tree: &ViewTree,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let count = tree.issues.len();
        let summary: SharedString = match count {
            0 => "No problems found on this screen.".into(),
            1 => "1 thing to fix on this screen.".into(),
            n => format!("{n} things to fix on this screen.").into(),
        };
        let weak = cx.entity().downgrade();
        let rows = tree.issues.iter().enumerate().map(|(ix, issue)| {
            let weak = weak.clone();
            let path = issue.path.clone();
            let selected = self.selected.as_ref() == Some(&issue.path);
            let tone = issue_tone(issue.kind, palette);
            let name = tree
                .node(&issue.path)
                .map_or_else(|| issue.role.clone(), |n| friendly(n));
            div()
                .id(SharedString::from(format!("inspect-issue-{ix}")))
                .w_full()
                .flex()
                .items_start()
                .gap(px(space::MD))
                .p(px(space::MD))
                .rounded(px(radii::CONTROL))
                .cursor_pointer()
                .tab_index(0)
                .when_else(
                    selected,
                    |el| el.bg(accent.soft.to_hsla()),
                    |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                )
                .tooltip_text("Show it on the screen")
                .on_click(move |_, _, cx| {
                    let path = path.clone();
                    let _ = weak.update(cx, |this, cx| this.select(path, cx));
                })
                .child(icon(issue_icon(issue.kind), 15., tone))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .text_size(px(typography::LABEL))
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(palette.text.to_hsla())
                                .child(SharedString::from(issue.kind.label())),
                        )
                        .child(
                            div()
                                .text_size(px(typography::CAPTION))
                                .text_color(palette.text_secondary.to_hsla())
                                .child(SharedString::from(format!("{name}. {}", issue.detail))),
                        ),
                )
                .into_any_element()
        });
        signal::card(palette)
            .child(signal::card_header(
                IconName::Accessibility,
                "Accessibility check",
                Some(summary),
                None,
                accent,
                palette,
            ))
            .children(rows)
            .into_any_element()
    }

    fn render_elements(
        &self,
        tree: &ViewTree,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut flat = Vec::new();
        flatten(&tree.root, &mut Vec::new(), 0, &mut flat);
        let total = flat.len();
        flat.truncate(MAX_ROWS);
        let weak = cx.entity().downgrade();
        let rows = flat.into_iter().map(|(path, depth, node)| {
            let weak = weak.clone();
            let selected = self.selected.as_ref() == Some(&path);
            let id = SharedString::from(format!(
                "inspect-node-{}",
                path.iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join("-")
            ));
            div()
                .id(id)
                .w_full()
                .h(px(28.))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(space::SM))
                .pl(px(space::SM + depth.min(12) as f32 * 12.))
                .pr(px(space::SM))
                .rounded(px(radii::CONTROL))
                .cursor_pointer()
                .when_else(
                    selected,
                    |el| el.bg(accent.soft.to_hsla()),
                    |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                )
                .on_click(move |_, _, cx| {
                    let path = path.clone();
                    let _ = weak.update(cx, |this, cx| this.select(path, cx));
                })
                .child(icon(
                    if node.interactive {
                        IconName::MousePointerClick
                    } else {
                        IconName::Square
                    },
                    12.,
                    if selected {
                        accent.accent
                    } else {
                        palette.muted
                    },
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(typography::LABEL))
                        .text_color(palette.text.to_hsla())
                        .child(SharedString::from(node.title().to_string())),
                )
                .child(
                    div()
                        .flex_none()
                        .max_w(px(120.))
                        .truncate()
                        .text_size(px(typography::CAPTION))
                        .text_color(palette.muted.to_hsla())
                        .child(SharedString::from(node.role.clone())),
                )
                .into_any_element()
        });
        let detail = if total > MAX_ROWS {
            format!("{total} elements, first {MAX_ROWS} listed")
        } else {
            format!("{total} elements")
        };
        signal::card(palette)
            .child(signal::card_header(
                IconName::ListTree,
                "Elements",
                Some(detail.into()),
                None,
                accent,
                palette,
            ))
            .child(
                div()
                    .id("inspect-elements")
                    .w_full()
                    .max_h(px(420.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(rows),
            )
            .into_any_element()
    }

    fn render_details(
        &self,
        tree: &ViewTree,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
    ) -> Option<AnyElement> {
        let node = tree.node(self.selected.as_ref()?)?;
        let f = &node.frame;
        let unit = tree.points_per_unit.max(f64::EPSILON);
        let size = format!("{:.0} × {:.0}", f.width / unit, f.height / unit);
        let place = format!("{:.0}, {:.0}", f.x / unit, f.y / unit);
        let text = |value: &Option<String>| {
            SharedString::from(value.clone().unwrap_or_else(|| "None".to_string()))
        };
        Some(
            signal::card(palette)
                .child(signal::card_header(
                    IconName::Info,
                    friendly(node),
                    Some(SharedString::from(node.role.clone())),
                    None,
                    accent,
                    palette,
                ))
                .child(signal::detail_row("Label", text(&node.label), palette))
                .child(signal::detail_row("Value", text(&node.value), palette))
                .child(signal::detail_row(
                    "Identifier",
                    text(&node.identifier),
                    palette,
                ))
                .child(signal::detail_row(
                    "Size",
                    SharedString::from(size),
                    palette,
                ))
                .child(signal::detail_row(
                    "Position",
                    SharedString::from(place),
                    palette,
                ))
                .child(signal::detail_row(
                    "Can be tapped",
                    if node.interactive { "Yes" } else { "No" },
                    palette,
                ))
                .when_some(tree.note.clone(), |el, note| {
                    el.child(
                        div()
                            .text_size(px(typography::CAPTION))
                            .text_color(palette.muted.to_hsla())
                            .child(SharedString::from(note)),
                    )
                })
                .into_any_element(),
        )
    }
}

/// Decode a PNG into BGRA pixels for [`RenderImage`], off the UI thread.
fn decode(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>), BridgeError> {
    let mut rgba = image::load_from_memory(bytes)
        .map_err(|e| BridgeError::Io(format!("The screen picture could not be read: {e}")))?
        .into_rgba8();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok((rgba.width(), rgba.height(), rgba.into_raw()))
}

fn flatten<'a>(
    node: &'a ViewNode,
    path: &mut Vec<usize>,
    depth: usize,
    out: &mut Vec<(Vec<usize>, usize, &'a ViewNode)>,
) {
    out.push((path.clone(), depth, node));
    for (ix, child) in node.children.iter().enumerate() {
        path.push(ix);
        flatten(child, path, depth + 1, out);
        path.pop();
    }
}

fn friendly(node: &ViewNode) -> String {
    let title = node.title();
    if title == node.role {
        title.to_string()
    } else {
        format!("“{title}”")
    }
}

fn issue_tone(kind: IssueKind, palette: &StreamglassPalette) -> Color {
    match kind {
        IssueKind::MissingLabel => palette.danger,
        IssueKind::SmallTarget => palette.q_warn,
    }
}

fn issue_icon(kind: IssueKind) -> IconName {
    match kind {
        IssueKind::MissingLabel => IconName::EyeOff,
        IssueKind::SmallTarget => IconName::Shrink,
    }
}

impl SectionPanel for InspectPanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        accent: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if self.device.is_none() {
            return Vec::new();
        }
        let capture = cx.entity().downgrade();
        let live = capture.clone();
        let boxes = capture.clone();
        vec![
            SignalButton::new("inspect-tool-capture")
                .label(if self.reading_tree {
                    "Reading…"
                } else {
                    "Capture"
                })
                .icon(IconName::ScanEye)
                .tool()
                .enabled(!self.reading_tree)
                .tooltip("Read what is on the screen now")
                .on_click(move |_, _, cx| {
                    let _ = capture.update(cx, |this, cx| this.capture(cx));
                })
                .into_any_element(),
            SignalButton::new("inspect-tool-live")
                .label("Live picture")
                .icon(IconName::Video)
                .tool()
                .selected(self.live)
                .accent(*accent)
                .tooltip("Refresh the picture about once a second")
                .on_click(move |_, _, cx| {
                    let _ = live.update(cx, |this, cx| {
                        this.live = !this.live;
                        cx.notify();
                    });
                })
                .into_any_element(),
            SignalButton::new("inspect-tool-boxes")
                .label("Show problems")
                .icon(IconName::SquareDashedMousePointer)
                .tool()
                .selected(self.boxes)
                .accent(*accent)
                .tooltip("Outline the elements with accessibility problems")
                .on_click(move |_, _, cx| {
                    let _ = boxes.update(cx, |this, cx| {
                        this.boxes = !this.boxes;
                        cx.notify();
                    });
                })
                .into_any_element(),
        ]
    }
}

impl Render for InspectPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let access = gate(
            ShellSection::Inspect,
            Capability::ViewTree,
            &palette,
            &accent,
            cx,
        );
        let device = match &access {
            Gate::Ready(device) => Some(device.clone()),
            Gate::Blocked(_) => None,
        };
        let Some(device) = device else {
            self.device = None;
            return scroll_page("inspect-page", &palette)
                .child(gated_page(
                    ShellSection::Inspect,
                    None,
                    Vec::new(),
                    access,
                    |_| Vec::new(),
                    &palette,
                ))
                .into_any_element();
        };
        self.reset_for(&device, cx);
        if self.live && device.supports(Capability::Screenshot) {
            if self.live_reads.due(LIVE_EVERY) {
                self.read_picture(cx);
            }
            self.ticker.schedule(ShellSection::Inspect, LIVE_EVERY, cx);
        }

        let body: Vec<AnyElement> = match &self.tree {
            None => {
                let weak = cx.entity().downgrade();
                let (title, text) = match &self.tree_error {
                    Some(error) => ("Couldn't read the screen", error.clone()),
                    None => (
                        "Capture the screen to inspect it",
                        "See every element on screen and check it for accessibility problems."
                            .to_string(),
                    ),
                };
                vec![
                    signal::notice(
                        IconName::ScanEye,
                        title,
                        text,
                        Some(
                            SignalButton::new("inspect-capture")
                                .label(if self.reading_tree {
                                    "Reading the screen…"
                                } else {
                                    "Capture screen"
                                })
                                .icon(IconName::ScanEye)
                                .primary()
                                .accent(accent)
                                .enabled(!self.reading_tree)
                                .on_click(move |_, _, cx| {
                                    let _ = weak.update(cx, |this, cx| this.capture(cx));
                                })
                                .into_any_element(),
                        ),
                        &accent,
                        &palette,
                    )
                    .into_any_element(),
                ]
            }
            Some(tree) => {
                let view: &Context<Self> = cx;
                let side = div()
                    .flex_1()
                    .min_w(px(layout::CARD_MIN_WIDTH))
                    .flex()
                    .flex_col()
                    .gap(px(layout::PAGE_GAP))
                    .child(self.render_issues(tree, &accent, &palette, view))
                    .children(self.render_details(tree, &accent, &palette))
                    .child(self.render_elements(tree, &accent, &palette, view));
                vec![
                    signal::card_grid()
                        .items_start()
                        .child(self.render_screen(Some(tree), &accent, &palette))
                        .child(side)
                        .into_any_element(),
                ]
            }
        };
        let subtitle: SharedString = match &self.tree {
            Some(tree) if tree.truncated => "Only part of a very large screen was read.".into(),
            _ => ShellSection::Inspect.summary().into(),
        };
        scroll_page("inspect-page", &palette)
            .child(
                signal::page()
                    .child(signal::page_header(
                        ShellSection::Inspect.label(),
                        Some(subtitle),
                        Vec::new(),
                        &palette,
                    ))
                    .children(body),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamglass_platform::device_control::Rect;

    fn node(label: Option<&str>, children: Vec<ViewNode>) -> ViewNode {
        ViewNode {
            role: "Button".into(),
            label: label.map(str::to_string),
            value: None,
            identifier: None,
            frame: Rect {
                x: 0.,
                y: 0.,
                width: 10.,
                height: 10.,
            },
            interactive: true,
            children,
        }
    }

    #[test]
    fn flatten_walks_depth_first_with_paths() {
        let root = node(
            None,
            vec![
                node(Some("A"), vec![node(Some("B"), vec![])]),
                node(Some("C"), vec![]),
            ],
        );
        let mut out = Vec::new();
        flatten(&root, &mut Vec::new(), 0, &mut out);
        let paths: Vec<_> = out.iter().map(|(p, d, _)| (p.clone(), *d)).collect();
        assert_eq!(
            paths,
            vec![(vec![], 0), (vec![0], 1), (vec![0, 0], 2), (vec![1], 1)]
        );
    }

    #[test]
    fn friendly_names_quote_labels() {
        assert_eq!(friendly(&node(Some("Pay"), vec![])), "“Pay”");
        assert_eq!(friendly(&node(None, vec![])), "Button");
    }

    #[test]
    fn decode_turns_png_into_bgra() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(1, 1, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let (w, h, pixels) = decode(&png).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(pixels, vec![30, 20, 10, 255]);
    }
}
