//! Device app: the section rail and the frame the sections draw in. Network hosts the existing
//! workbench; the other sections live in [`super::panels`]. Only shown while
//! [`AppStore::device_shell_enabled`].

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyView, App, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    SharedString, StatefulInteractiveElement as _, Styled as _, div,
};

use super::common::{self, TooltipText as _, icon};
use crate::components;
use crate::shell::{DeviceKind, ShellSection};
use crate::state::AppStore;
use crate::theme::{Color, StreamglassPalette, layout, metrics, radii, space, typography};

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

/// The section rail: every section the current device offers, with its name and shortcut.
#[must_use]
pub fn render_section_rail(store: &AppStore, palette: &StreamglassPalette) -> AnyElement {
    let current = store.shell_section();
    let accent = palette.platform(store.shell_platform());
    let ring = components::focus_ring_shadow(palette);
    let sections = store.shell_device_kind().sections();
    let mut items: Vec<AnyElement> = Vec::with_capacity(sections.len() + 2);
    items.push(
        div()
            .px(px(space::MD + 2.))
            .pb(px(space::MD))
            .text_size(px(typography::RAIL_GROUP))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.muted.to_hsla())
            .child(SharedString::from("DEVICE"))
            .into_any_element(),
    );
    for &section in sections {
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
                .w_full()
                .h(px(layout::RAIL_ITEM_HEIGHT))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(space::MD + 2.))
                .px(px(space::MD + 2.))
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
                .tooltip_text(section.summary())
                .on_click(move |_, _, cx| go_to_section(section, cx))
                .child(icon(section_icon(section), metrics::ICON, tint))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(typography::BODY))
                        .font_weight(if selected {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::NORMAL
                        })
                        .text_color(
                            if selected {
                                palette.text
                            } else {
                                palette.text_secondary
                            }
                            .to_hsla(),
                        )
                        .child(SharedString::from(section.label())),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(typography::RAIL_GROUP))
                        .text_color(palette.muted.to_hsla())
                        .child(SharedString::from(section.shortcut())),
                )
                .into_any_element(),
        );
        if section == ShellSection::Network {
            items.push(
                div()
                    .h(px(1.))
                    .mx(px(space::MD + 2.))
                    .my(px(space::MD))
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
        .gap(px(space::XXS))
        .px(px(space::MD + 2.))
        .py(px(space::LG + 2.))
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
