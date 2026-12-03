//! Status footer (`App.tsx:525`, 26px): capture status dot + label, request count, and the
//! `active-tools` chips aligned to the right.

use crate::zoom::px;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, div,
};

use super::common::TooltipText as _;
use crate::bridge::{SettingsSection, SetupPage, ToolId, UtilityWindowRoute};
use crate::state::{ActiveToolChip, AppStore, CaptureStatus};
use crate::theme::{StreamglassPalette, metrics, radii, typography};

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
    div()
        .id("status-footer")
        .h(px(metrics::FOOTER_HEIGHT))
        .flex_none()
        .px(px(12.))
        .flex()
        .items_center()
        .gap(px(12.))
        .border_t_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
        .text_color(palette.muted.to_hsla())
        .text_size(px(11.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .flex_none()
                .child(
                    div()
                        .size(px(7.))
                        .rounded_full()
                        .bg(status_dot(palette, status).to_hsla()),
                )
                .child(SharedString::from(status.footer_label())),
        )
        .child(
            div()
                .flex_none()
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
                .pl(px(8.))
                .overflow_hidden()
                .child(
                    div()
                        .id("active-tools")
                        .flex()
                        .items_center()
                        .min_w_0()
                        .max_w_full()
                        .gap(px(6.))
                        .overflow_x_scroll()
                        .children(chips.iter().enumerate().map(|(idx, chip)| {
                            let suspended = matches!(chip, ActiveToolChip::Suspended);
                            let label = chip.label();
                            let route = chip_route(chip);
                            div()
                                .id(("footer-chip", idx))
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap(px(5.))
                                .px(px(6.))
                                .py(px(1.))
                                .rounded(px(radii::FOOTER_CHIP))
                                .when_else(
                                    suspended,
                                    |el| el.text_color(palette.q_warn.to_hsla()),
                                    |el| {
                                        el.bg(palette
                                            .accent
                                            .mix(crate::theme::Color::TRANSPARENT, 10.0)
                                            .to_hsla())
                                            .text_color(palette.text_secondary.to_hsla())
                                    },
                                )
                                .text_size(px(typography::FOOTER_CHIP))
                                .font_weight(FontWeight::MEDIUM)
                                .when(!suspended, |el| {
                                    el.child(
                                        div()
                                            .size(px(5.))
                                            .rounded_full()
                                            .bg(palette.accent.to_hsla()),
                                    )
                                })
                                .when_some(route, |el, route| {
                                    el.cursor_pointer()
                                        .hover(|s| s.bg(palette.hover.to_hsla()))
                                        .tooltip_text(format!("Open {label}"))
                                        .on_click(move |_, _, cx| {
                                            super::common::route(route.clone(), cx)
                                        })
                                })
                                .when(suspended, |el| el.cursor_default())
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
