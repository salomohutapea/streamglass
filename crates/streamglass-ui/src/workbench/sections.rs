//! Device-first shell (preview): the section rail and the sections other than Network, which
//! hosts the existing workbench unchanged. Only shown while [`AppStore::device_shell_enabled`].

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div,
};

use super::common::{self, TooltipText as _, icon};
use crate::components;
use crate::shell::{DeviceKind, ShellSection};
use crate::state::AppStore;
use crate::theme::{StreamglassPalette, metrics, radii, space, typography};

#[must_use]
pub fn section_icon(section: ShellSection) -> IconName {
    match section {
        ShellSection::Overview => IconName::Gauge,
        ShellSection::Activity => IconName::Activity,
        ShellSection::Network => IconName::Network,
        ShellSection::Logs => IconName::FileText,
        ShellSection::Storage => IconName::HardDrive,
        ShellSection::Simulate => IconName::Crosshair,
        ShellSection::Inspect => IconName::Layers,
    }
}

#[must_use]
pub fn device_kind_icon(kind: DeviceKind) -> IconName {
    match kind {
        DeviceKind::AllDevices => IconName::Layers,
        DeviceKind::Mac => IconName::Laptop,
        DeviceKind::IosSimulator => IconName::Smartphone,
        DeviceKind::AndroidEmulator | DeviceKind::AndroidDevice => IconName::Bot,
        DeviceKind::NetworkClient => IconName::Globe,
    }
}

/// Show `section` and keep the choice for the next launch.
pub fn go_to_section(section: ShellSection, cx: &mut App) {
    common::update_store(cx, true, |s, _| {
        s.select_shell_section(section);
    });
}

/// The vertical rail of sections the current device offers, in rail order.
#[must_use]
pub fn render_section_rail(store: &AppStore, palette: &StreamglassPalette) -> AnyElement {
    let current = store.shell_section();
    let items = store.shell_device_kind().sections().iter().map(|&section| {
        let selected = section == current;
        let tint = if selected {
            palette.selection_icon
        } else {
            palette.text_secondary
        };
        let label_color = if selected {
            palette.selection_text
        } else {
            palette.muted
        };
        div()
            .id(SharedString::from(format!(
                "shell-rail-{}",
                section.as_str()
            )))
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(space::XXS))
            .py(px(space::SM))
            .rounded(px(radii::SELECTED_ROW))
            .cursor_pointer()
            .when_else(
                selected,
                |el| el.bg(palette.selection.to_hsla()),
                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
            )
            .tooltip_text(format!("{} ({})", section.label(), section.shortcut()))
            .on_click(move |_, _, cx| go_to_section(section, cx))
            .child(icon(section_icon(section), metrics::ICON, tint))
            .child(
                div()
                    .text_size(px(typography::FOOTER_CHIP))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(label_color.to_hsla())
                    .child(SharedString::from(section.label())),
            )
            .into_any_element()
    });
    div()
        .id("shell-section-rail")
        .flex_none()
        .h_full()
        .w(px(metrics::SECTION_RAIL_WIDTH))
        .flex()
        .flex_col()
        .gap(px(space::XS))
        .p(px(space::SM))
        .bg(palette.sidebar.to_hsla())
        .border_r_1()
        .border_color(palette.line_subtle.to_hsla())
        .children(items)
        .into_any_element()
}

/// Any section other than Network, filling the space beside the rail; `overview` is the
/// Overview panel, which keeps its own state.
#[must_use]
pub fn render_section(
    store: &AppStore,
    palette: &StreamglassPalette,
    overview: AnyElement,
) -> AnyElement {
    let section = store.shell_section();
    let body = match section {
        ShellSection::Overview => overview,
        other => components::empty_state(
            section_icon(other),
            format!("{} is coming", other.label()),
            Some(other.summary().into()),
            palette,
        )
        .into_any_element(),
    };
    div()
        .id("shell-section")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .when(section != ShellSection::Overview, |el| {
            el.items_center().justify_center()
        })
        .overflow_y_scroll()
        .bg(palette.bg.to_hsla())
        .child(body)
        .into_any_element()
}
