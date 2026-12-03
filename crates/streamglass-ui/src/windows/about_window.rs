//! About window (`AboutWindow.tsx`, `about.css`, 380×560, not resizable, spec §3.I).
//!
//! A fully draggable (transparent) header, an 84px logo tile, "Streamglass", "Version <x>", the
//! tagline, a bordered list of four links (52px rows) and the copyright footer. The version comes
//! from `UiBackendBridge::about_info`, falling back to this crate's version.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Context, FocusHandle, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    transparent_black,
};

use super::ui;
use crate::actions::{CloseAuxWindow, contexts};
use crate::components;
use crate::menu::MenuWindowRole;
use crate::theme::{Color, metrics, radii, typography};

/// `(label, hint, url, glyph)` in order.
pub const ABOUT_LINKS: [(&str, &str, &str, &str); 4] = [
    (
        "Report an issue",
        "github.com/…/issues",
        "https://github.com/salomohutapea/streamglass/issues",
        "🐞",
    ),
    ("Contact", "me@salomo.dev", "mailto:me@salomo.dev", "✉"),
    (
        "Source code",
        "github.com/salomohutapea/streamglass",
        "https://github.com/salomohutapea/streamglass",
        "⑂",
    ),
    (
        "MIT License",
        "Free software",
        "https://github.com/salomohutapea/streamglass/blob/main/LICENSE",
        "⚖",
    ),
];
/// Product tagline shown under the version in the About window.
pub const TAGLINE: &str = "Inspect HTTP, HTTPS and SSE traffic.";
/// Copyright footer text shown at the bottom of the About window.
pub const COPYRIGHT: &str = "© 2026 Salomo Hutapea";
const THIRD_PARTY_NOTICES: &str = include_str!("../../../../THIRD_PARTY_NOTICES.md");

fn about_icon(index: usize) -> IconName {
    match index {
        0 => IconName::Bug,
        1 => IconName::Mail,
        2 => IconName::GitFork,
        _ => IconName::Scale,
    }
}

/// Formats an application version string for display in the About window.
#[must_use]
pub fn version_label(version: &str) -> String {
    let v = version.trim().trim_start_matches('v');
    if v.is_empty() {
        String::new()
    } else {
        format!("Version {v}")
    }
}

/// Utility window displaying Streamglass version info, links, and license.
pub struct AboutWindow {
    version: String,
    focus: FocusHandle,
    show_licenses: bool,
    notices_copied: bool,
}

impl AboutWindow {
    /// Creates the About window and queries the backend for the live version string.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        ui::spawn_bridge(
            cx,
            |b| b.about_info(),
            |this: &mut Self, r, _| {
                if let Ok(info) = r {
                    this.version = info.version;
                }
            },
        );
        crate::set_focused_menu_role(MenuWindowRole::Editor, cx);
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            focus,
            show_licenses: false,
            notices_copied: false,
        }
    }

    fn licenses(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let entries = THIRD_PARTY_NOTICES
            .split_once("## Components\n")
            .and_then(|(_, section)| section.split_once("\n## License texts and notices"))
            .map_or("", |(table, _)| table)
            .lines()
            .filter_map(|line| {
                let mut columns = line.strip_prefix("| ")?.split(" | ");
                let name = columns.next()?;
                let version = columns.next()?;
                let license = columns.next()?;
                let source = columns
                    .next()?
                    .strip_prefix("[Source](")?
                    .strip_suffix(") |")?;
                Some((name, version, license, source))
            });

        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .px(px(24.0))
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        Button::new("about-back")
                            .ghost()
                            .label("Back")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_licenses = false;
                                this.notices_copied = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("about-copy-notices")
                            .ghost()
                            .label(if self.notices_copied {
                                "Copied"
                            } else {
                                "Copy notices"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                ui::copy_text(THIRD_PARTY_NOTICES, cx);
                                this.notices_copied = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(ui::strong("Third-party licenses"))
            .child(
                div()
                    .id("about-license-list")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .children(entries.enumerate().map(
                        |(index, (name, version, license, source))| {
                            div()
                                .py(px(8.0))
                                .border_b_1()
                                .border_color(p.line.to_hsla())
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .min_w(px(0.0))
                                        .flex()
                                        .flex_col()
                                        .child(ui::strong(format!("{name} {version}")))
                                        .child(div().text_color(p.muted.to_hsla()).child(license)),
                                )
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "about-license-source-{index}"
                                    )))
                                    .ghost()
                                    .label("Source")
                                    .on_click(move |_, _, cx| cx.open_url(source)),
                                )
                        },
                    )),
            )
    }
}

fn logo_tile() -> impl IntoElement {
    div()
        .size(px(84.0))
        .flex_none()
        .rounded(px(radii::ABOUT_LOGO))
        .shadow(components::menu_shadow(Color {
            r: 0,
            g: 0,
            b: 0,
            a: 0x55,
        }))
        .child(components::brand::logo(84.0))
}

impl Render for AboutWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = ui::palette(cx);
        let mut links = div()
            .mx(px(24.0))
            .flex()
            .flex_col()
            .rounded(px(radii::ABOUT_LINKS))
            .border_1()
            .border_color(p.line.to_hsla())
            .overflow_hidden();
        for (i, (label, hint, url, _glyph)) in ABOUT_LINKS.into_iter().enumerate() {
            links = links.child(
                div()
                    .id(SharedString::from(format!("about-link-{i}")))
                    .h(px(52.0))
                    .px(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .cursor_pointer()
                    .when(i > 0, |d| d.border_t_1().border_color(p.line.to_hsla()))
                    .hover(|s| s.bg(p.hover.to_hsla()))
                    .on_click(move |_, _, cx| cx.open_url(url))
                    .child(
                        div()
                            .flex_none()
                            .child(ui::icon(about_icon(i), 16.0, p.accent)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .min_w(px(0.0))
                            .child(ui::strong(label))
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(p.muted.to_hsla())
                                    .child(hint),
                            ),
                    ),
            );
        }
        links = links.child(
            Button::new("about-third-party-licenses")
                .ghost()
                .label("Third-party licenses")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.show_licenses = true;
                    cx.notify();
                })),
        );
        let licenses = self
            .show_licenses
            .then(|| self.licenses(cx).into_any_element());
        // The window root hooks the drag state so a press that starts in the header keeps moving
        // the window after the pointer leaves it.
        components::window_drag_root(
            div()
                .key_context(contexts::AUX_WINDOW)
                .track_focus(&self.focus)
                .on_action(cx.listener(|_, _: &CloseAuxWindow, window, cx| {
                    components::close_current_window(window, cx);
                }))
                .size_full()
                .flex()
                .flex_col()
                .bg(p.panel.to_hsla())
                .text_color(p.text.to_hsla())
                .text_size(px(typography::BASE))
                // `.about-header`: transparent, borderless, but still a full-width drag region.
                .child(
                    components::window_header_frame(
                        "about-header",
                        metrics::WINDOW_HEADER_HEIGHT,
                        &p,
                    )
                    .border_b_0()
                    .bg(transparent_black()),
                )
                .when_some(licenses, |d, licenses| d.child(licenses))
                .when(!self.show_licenses, |d| {
                    d.child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(6.0))
                            .pt(px(10.0))
                            .pb(px(20.0))
                            .child(logo_tile())
                            .child(
                                div()
                                    .mt(px(10.0))
                                    .text_size(px(typography::ABOUT_TITLE))
                                    .font_weight(FontWeight(650.0))
                                    .child("Streamglass"),
                            )
                            .child(
                                div()
                                    .min_h(px(15.0))
                                    .text_size(px(12.0))
                                    .text_color(p.muted.to_hsla())
                                    .child(SharedString::from(version_label(&self.version))),
                            )
                            .child(
                                div()
                                    .mt(px(6.0))
                                    .max_w(px(220.0))
                                    .text_center()
                                    .text_size(px(12.0))
                                    .text_color(p.muted.to_hsla())
                                    .child(TAGLINE),
                            ),
                    )
                    .child(links)
                    .child(div().flex_1())
                })
                .child(
                    div()
                        .px(px(24.0))
                        .py(px(16.0))
                        .flex()
                        .justify_center()
                        .text_size(px(10.0))
                        .text_color(p.muted.to_hsla())
                        .child(COPYRIGHT),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_links() {
        assert_eq!(version_label("1.1.4"), "Version 1.1.4");
        assert_eq!(version_label("v1.1.4"), "Version 1.1.4");
        assert_eq!(version_label(" "), "");
        assert_eq!(
            ABOUT_LINKS.map(|l| l.0),
            ["Report an issue", "Contact", "Source code", "MIT License"]
        );
    }
}
