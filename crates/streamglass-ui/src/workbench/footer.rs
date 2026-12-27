//! Status footer (`App.tsx:525`, 26px): capture status dot + label, request count, and the
//! `active-tools` chips aligned to the right.
//!
//! By design, the footer does not display a proxy address (keeping the 26px strip uncluttered for
//! active-tool chips); the proxy address and its copy/settings popover live in the toolbar status
//! capsule and, at narrow widths, in the toolbar overflow menu.

use crate::zoom::px;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString,
    StatefulInteractiveElement as _, Styled as _, Toggled, div,
};

use super::common::TooltipText as _;
use crate::bridge::{SettingsSection, SetupPage, ToolId, UtilityWindowRoute};
use crate::components::focusable_button_inset;
use crate::state::{ActiveToolChip, AppStore, CaptureStatus};
use crate::theme::{Color, StreamglassPalette, metrics, radii, space, typography};

/// Footer count: `N requests` (`1 request`), with ` of M` while filters hide rows.
pub fn request_count_label(shown: usize, total: usize) -> String {
    let noun = if shown == 1 { "request" } else { "requests" };
    if shown == total {
        format!("{shown} {noun}")
    } else {
        format!("{shown} of {total} {noun}")
    }
}

/// Footer dot color for a capture status.
pub fn status_dot(palette: &StreamglassPalette, status: CaptureStatus) -> crate::theme::Color {
    palette.capture_dot_color(
        status == CaptureStatus::Recording,
        status == CaptureStatus::Paused,
    )
}

/// The chips the footer shows (`active_tool_chips`), as labels.
pub fn chip_labels(chips: &[ActiveToolChip]) -> Vec<String> {
    chips.iter().map(ActiveToolChip::label).collect()
}

/// Target utility window route for a footer chip (`App.tsx:525`), or `None` for non-interactive status chips.
pub fn chip_route(chip: &ActiveToolChip) -> Option<UtilityWindowRoute> {
    match chip {
        ActiveToolChip::CustomFields(_) => Some(UtilityWindowRoute::Tools {
            tool: Some(ToolId::CustomFields),
            record_id: None,
        }),
        ActiveToolChip::Assertions(_) => Some(UtilityWindowRoute::Tools {
            tool: Some(ToolId::Assertions),
            record_id: None,
        }),
        ActiveToolChip::RepeatingRequests => Some(UtilityWindowRoute::Tools {
            tool: Some(ToolId::Repeat),
            record_id: None,
        }),
        ActiveToolChip::Scenarios => Some(UtilityWindowRoute::Tools {
            tool: Some(ToolId::Scenarios),
            record_id: None,
        }),
        ActiveToolChip::SslInspection(_) => Some(UtilityWindowRoute::Settings {
            section: Some(SettingsSection::Tls),
        }),
        ActiveToolChip::MacCapture => Some(UtilityWindowRoute::ConnectDevice {
            page: Some(SetupPage::Mac),
        }),
        ActiveToolChip::Suspended => None,
        ActiveToolChip::Breakpoints => Some(UtilityWindowRoute::Breakpoints { record_id: None }),
        ActiveToolChip::Scripts => Some(UtilityWindowRoute::Scripts { record_id: None }),
        ActiveToolChip::MapLocal(_) => Some(UtilityWindowRoute::Tools {
            tool: Some(ToolId::MapLocal),
            record_id: None,
        }),
        ActiveToolChip::NetworkConditioning => Some(UtilityWindowRoute::Tools {
            tool: Some(ToolId::NetworkConditioner),
            record_id: None,
        }),
    }
}

/// Render the footer from the store.
pub fn render_footer(
    store: &AppStore,
    palette: &StreamglassPalette,
    shown: usize,
    _cx: &App,
) -> impl IntoElement {
    let status = store.capture_status();
    let chips = store.active_tool_chips();
    let total = store.snapshot.records.len();
    let can_toggle = !store.busy && status != CaptureStatus::Disconnected;
    let status_text_color = match status {
        CaptureStatus::Recording => palette.text_secondary,
        CaptureStatus::Paused => palette.q_warn,
        CaptureStatus::Stopped | CaptureStatus::Disconnected => palette.danger,
    };
    let filtered = shown != total;
    let hidden = total.saturating_sub(shown);
    let hover_bg = palette.hover.to_hsla();
    let press_bg = palette.selection.opacity(0.45).to_hsla();
    let chip_hover_bg = palette.accent.mix(Color::TRANSPARENT, 20.0).to_hsla();
    let chip_hover_border = palette.accent.mix(Color::TRANSPARENT, 40.0).to_hsla();
    let chip_active_bg = palette.accent.mix(Color::TRANSPARENT, 28.0).to_hsla();
    let chip_hover_text = palette.text.to_hsla();
    div()
        .id("status-footer")
        .h(px(metrics::FOOTER_HEIGHT))
        .flex_none()
        .px(px(space::LG))
        .flex()
        .items_center()
        .gap(px(space::MD))
        .border_t_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
        .text_color(palette.muted.to_hsla())
        .text_size(px(typography::BADGE))
        .child(
            div()
                .id("footer-status")
                .h(px(metrics::BADGE_HEIGHT))
                .px(px(space::XS))
                .rounded(px(radii::FOOTER_CHIP))
                .flex()
                .items_center()
                .gap(px(space::SM))
                .flex_none()
                .text_color(status_text_color.to_hsla())
                .when(can_toggle, |el| {
                    let toggled = if status == CaptureStatus::Recording {
                        Toggled::True
                    } else {
                        Toggled::False
                    };
                    focusable_button_inset(
                        el.cursor_pointer()
                            .aria_label(status.capture_button_aria())
                            .aria_toggled(toggled)
                            .hover(move |s| s.bg(hover_bg))
                            .active(move |s| s.bg(press_bg))
                            .tooltip_text(format!("{} (⇧⌘P)", status.capture_button_aria()))
                            .on_click(|_, _, cx| super::common::toggle_capture(cx)),
                        palette,
                    )
                })
                .when(!can_toggle, |el| el.role(Role::Status))
                .child(
                    div()
                        // Optical 7px indicator dot centered inside the 26px footer bar.
                        .size(px(7.))
                        .rounded_full()
                        .bg(status_dot(palette, status).to_hsla()),
                )
                .child(match store.unavailable_port() {
                    Some(port) => SharedString::from(format!("Port {port} unavailable")),
                    None => SharedString::from(status.footer_label()),
                }),
        )
        .child(
            div()
                .flex_none()
                .w(px(1.))
                .h(px(12.))
                .bg(palette.line.to_hsla()),
        )
        .child(
            div()
                .id("footer-count")
                .flex_none()
                .when(filtered, |el| {
                    let noun = if hidden == 1 { "request" } else { "requests" };
                    el.text_color(palette.text_secondary.to_hsla())
                        .font_weight(FontWeight::MEDIUM)
                        .tooltip_text(format!("Filters are hiding {hidden} {noun}"))
                })
                .child(SharedString::from(request_count_label(shown, total))),
        )
        // The outer box right-aligns the chip row while everything fits. The inner row shrinks to
        // the available width and scrolls from its START, so the first chip is never cut mid-glyph
        // (`justify_end` + `overflow_x_scroll` used to clip the head of the row at 700-860px).
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_end()
                .pl(px(space::MD))
                .overflow_hidden()
                .child(
                    div()
                        .id("active-tools")
                        .flex()
                        .items_center()
                        .min_w_0()
                        .max_w_full()
                        .gap(px(space::SM))
                        .overflow_x_scroll()
                        .children(chips.iter().enumerate().map(|(idx, chip)| {
                            let suspended = matches!(chip, ActiveToolChip::Suspended);
                            let label = chip.label();
                            let route = chip_route(chip);
                            div()
                                .id(("footer-chip", idx))
                                .h(px(metrics::BADGE_HEIGHT))
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(space::XS))
                                .px(px(space::SM))
                                .rounded(px(radii::FOOTER_CHIP))
                                .border_1()
                                .whitespace_nowrap()
                                .when_else(
                                    suspended,
                                    |el| {
                                        el.bg(palette
                                            .q_warn
                                            .mix(Color::TRANSPARENT, 12.0)
                                            .to_hsla())
                                            .border_color(
                                                palette
                                                    .q_warn
                                                    .mix(Color::TRANSPARENT, 30.0)
                                                    .to_hsla(),
                                            )
                                            .text_color(palette.q_warn.to_hsla())
                                    },
                                    |el| {
                                        el.bg(palette
                                            .accent
                                            .mix(Color::TRANSPARENT, 10.0)
                                            .to_hsla())
                                            .border_color(
                                                palette
                                                    .accent
                                                    .mix(Color::TRANSPARENT, 22.0)
                                                    .to_hsla(),
                                            )
                                            .text_color(palette.text_secondary.to_hsla())
                                    },
                                )
                                .text_size(px(typography::FOOTER_CHIP))
                                .font_weight(FontWeight::MEDIUM)
                                .child(
                                    div()
                                        // Optical 5px status dot inside an 18px chip.
                                        .size(px(5.))
                                        .rounded_full()
                                        .bg(if suspended {
                                            palette.q_warn.to_hsla()
                                        } else {
                                            palette.accent.to_hsla()
                                        }),
                                )
                                .when_some(route, |el, route| {
                                    let aria = format!("Open {label}");
                                    focusable_button_inset(
                                        el.cursor_pointer()
                                            .aria_label(aria.clone())
                                            .hover(move |s| {
                                                s.bg(chip_hover_bg)
                                                    .border_color(chip_hover_border)
                                                    .text_color(chip_hover_text)
                                            })
                                            .active(move |s| s.bg(chip_active_bg))
                                            .tooltip_text(aria)
                                            .on_click(move |_, _, cx| {
                                                super::common::route(route.clone(), cx)
                                            }),
                                        palette,
                                    )
                                })
                                .when(suspended, |el| {
                                    el.role(Role::Status).cursor_default().tooltip_text(
                                        "Rules and traffic tools are suspended while capture is paused or stopped",
                                    )
                                })
                                .child(SharedString::from(label))
                        })),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_count_pluralizes_and_shows_filtered_total() {
        assert_eq!(request_count_label(1, 1), "1 request");
        assert_eq!(request_count_label(0, 0), "0 requests");
        assert_eq!(request_count_label(3, 10), "3 of 10 requests");
    }

    #[test]
    fn footer_chips_keep_renderer_order() {
        let chips = vec![
            ActiveToolChip::CustomFields(2),
            ActiveToolChip::Breakpoints,
            ActiveToolChip::MapLocal(1),
        ];
        assert_eq!(
            chip_labels(&chips),
            ["Custom fields · 2", "Breakpoints", "Map Local · 1"]
        );
    }

    #[test]
    fn status_dot_follows_capture_state() {
        let p = StreamglassPalette::dark();
        assert_eq!(status_dot(&p, CaptureStatus::Recording), p.q_get);
        assert_eq!(status_dot(&p, CaptureStatus::Paused), p.q_warn);
        assert_eq!(status_dot(&p, CaptureStatus::Stopped), p.danger);
    }

    #[test]
    fn chip_route_maps_every_active_tool_chip() {
        assert_eq!(
            chip_route(&ActiveToolChip::CustomFields(2)),
            Some(UtilityWindowRoute::Tools {
                tool: Some(ToolId::CustomFields),
                record_id: None
            })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::Assertions(3)),
            Some(UtilityWindowRoute::Tools {
                tool: Some(ToolId::Assertions),
                record_id: None
            })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::RepeatingRequests),
            Some(UtilityWindowRoute::Tools {
                tool: Some(ToolId::Repeat),
                record_id: None
            })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::Scenarios),
            Some(UtilityWindowRoute::Tools {
                tool: Some(ToolId::Scenarios),
                record_id: None
            })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::SslInspection(4)),
            Some(UtilityWindowRoute::Settings {
                section: Some(SettingsSection::Tls)
            })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::MacCapture),
            Some(UtilityWindowRoute::ConnectDevice {
                page: Some(SetupPage::Mac)
            })
        );
        assert_eq!(chip_route(&ActiveToolChip::Suspended), None);
        assert_eq!(
            chip_route(&ActiveToolChip::Breakpoints),
            Some(UtilityWindowRoute::Breakpoints { record_id: None })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::Scripts),
            Some(UtilityWindowRoute::Scripts { record_id: None })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::MapLocal(1)),
            Some(UtilityWindowRoute::Tools {
                tool: Some(ToolId::MapLocal),
                record_id: None
            })
        );
        assert_eq!(
            chip_route(&ActiveToolChip::NetworkConditioning),
            Some(UtilityWindowRoute::Tools {
                tool: Some(ToolId::NetworkConditioner),
                record_id: None
            })
        );
    }
}
