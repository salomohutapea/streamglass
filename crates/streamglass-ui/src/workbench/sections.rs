//! Device app: the section rail and the frame the sections draw in. Network hosts the existing
//! workbench; the other sections live in [`super::panels`]. Only shown while
//! [`AppStore::device_shell_enabled`].

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, App, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div,
};

use super::common::{self, TooltipText as _, icon};
use crate::components;
use crate::shell::{DeviceKind, ShellSection};
use crate::state::AppStore;
use crate::theme::{Color, StreamglassPalette, metrics, radii, space};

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
        ShellSection::Profiler => IconName::Cpu,
        ShellSection::Screen => IconName::Smartphone,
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

/// One button on the rail: what it opens and what its tooltip says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RailItem {
    pub section: ShellSection,
    pub tooltip: String,
    pub divider_after: bool,
}

/// The rail's buttons in order; the name and shortcut are the tooltip because there is no text.
#[must_use]
pub fn rail_items(sections: &[ShellSection]) -> Vec<RailItem> {
    sections
        .iter()
        .map(|&section| RailItem {
            section,
            tooltip: format!("{}  {}", section.label(), section.shortcut()),
            divider_after: section == ShellSection::Network,
        })
        .collect()
}

/// The section rail: a narrow strip of icons, one per section the current device offers.
#[must_use]
pub fn render_section_rail(store: &AppStore, palette: &StreamglassPalette) -> AnyElement {
    let current = store.shell_section();
    let accent = palette.platform(store.shell_platform());
    let ring = components::focus_ring_shadow(palette);
    let mut items: Vec<AnyElement> = Vec::new();
    for item in rail_items(store.shell_device_kind().sections()) {
        let section = item.section;
        let selected = section == current;
        let tint = if selected {
            accent.accent
        } else {
            palette.text_secondary
        };
        let ring = ring.clone();
        items.push(
            div()
                .id(SharedString::from(format!(
                    "shell-rail-{}",
                    section.as_str()
                )))
                .relative()
                .w(px(metrics::RAIL_BUTTON))
                .h(px(metrics::RAIL_BUTTON))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(radii::CONTROL))
                .border_1()
                .cursor_pointer()
                .tab_index(0)
                .focus_visible(move |s| s.shadow(ring))
                .when_else(
                    selected,
                    |el| {
                        el.bg(palette.panel.to_hsla())
                            .border_color(palette.line.to_hsla())
                    },
                    |el| {
                        el.border_color(Color::TRANSPARENT.to_hsla())
                            .hover(|s| s.bg(palette.hover.to_hsla()))
                    },
                )
                .tooltip_text(item.tooltip)
                .on_click(move |_, _, cx| go_to_section(section, cx))
                .when(selected, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left(px(-space::XS))
                            .top(px(space::SM))
                            .bottom(px(space::SM))
                            .w(px(3.))
                            .rounded(px(2.))
                            .bg(accent.accent.to_hsla()),
                    )
                })
                .child(icon(section_icon(section), metrics::ICON, tint))
                .into_any_element(),
        );
        if item.divider_after {
            items.push(
                div()
                    .h(px(1.))
                    .w(px(metrics::RAIL_BUTTON - space::MD))
                    .my(px(space::XS))
                    .bg(palette.line.to_hsla())
                    .into_any_element(),
            );
        }
    }
    div()
        .id("shell-section-rail")
        .flex_none()
        .h_full()
        .w(px(metrics::SECTION_RAIL_WIDTH))
        .flex()
        .flex_col()
        .items_center()
        .gap(px(space::XXS))
        .py(px(space::LG))
        .overflow_y_scroll()
        .bg(palette.sidebar.to_hsla())
        .border_r_1()
        .border_color(palette.line.to_hsla())
        .children(items)
        .into_any_element()
}

/// The section in view beside the rail; each section scrolls itself.
#[must_use]
pub fn render_section(palette: &StreamglassPalette, view: AnyView) -> AnyElement {
    div()
        .id("shell-section")
        .flex_1()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(palette.bg.to_hsla())
        .child(view)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::metrics;

    #[test]
    fn every_section_gets_one_button_named_in_its_tooltip() {
        let items = rail_items(&ShellSection::ALL);
        assert_eq!(items.len(), ShellSection::ALL.len());
        for item in &items {
            assert!(item.tooltip.starts_with(item.section.label()));
            assert!(item.tooltip.contains(item.section.shortcut()));
        }
    }

    #[test]
    fn a_divider_follows_network_only() {
        let dividers: Vec<_> = rail_items(&ShellSection::ALL)
            .into_iter()
            .filter(|i| i.divider_after)
            .map(|i| i.section)
            .collect();
        assert_eq!(dividers, [ShellSection::Network]);
    }

    #[test]
    fn the_rail_is_a_narrow_strip_that_fits_its_buttons() {
        assert!(metrics::SECTION_RAIL_WIDTH <= 48.);
        assert!(metrics::RAIL_BUTTON <= metrics::SECTION_RAIL_WIDTH - 8.);
    }
}
