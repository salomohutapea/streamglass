//! Token-driven visual primitives shared by every window.
//!
//! Every helper takes the active [`StreamglassPalette`] so the same tokens as the Electron
//! renderer (`style.css`, `lab.css`, `aux-window.css`) are used in both themes. Nothing here owns
//! state.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    AnyElement, App, BoxShadow, Div, FontWeight, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement, Styled as _, div, point,
};

use crate::theme::{
    ActiveStreamglassTheme, BannerTone, Color, StreamglassPalette, metrics, radii, typography,
};

/// A Lucide icon sized in pixels and colored from a palette color.
#[must_use]
pub fn icon(name: IconName, size: f32, color: Color) -> Icon {
    Icon::new(name).size(px(size)).text_color(color.to_hsla())
}

/// Resolved monospace font (`SF Mono` → `SFMono-Regular` → `Menlo`).
#[must_use]
pub fn mono_font(cx: &App) -> SharedString {
    cx.try_global::<ActiveStreamglassTheme>()
        .map(|t| t.mono_font)
        .unwrap_or(typography::MONO_FONT_FALLBACK)
        .into()
}

/// Menu/popover shadow `0 8px 30px #0006`.
#[must_use]
pub fn menu_shadow(color: Color) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: color.to_hsla(),
        offset: point(px(0.), px(8.)),
        blur_radius: px(30.),
        spread_radius: px(0.),
        inset: false,
    }]
}

/// `title="…"` for any stateful element (gpui-component `Tooltip`).
pub trait TooltipText: StatefulInteractiveElement + Sized {
    /// Attaches a plain-text tooltip using `text`.
    fn tooltip_text(self, text: impl Into<SharedString>) -> Self {
        let text: SharedString = text.into();
        self.tooltip(move |window, cx| Tooltip::new(text.to_string()).build(window, cx))
    }
}

impl<T: StatefulInteractiveElement + Sized> TooltipText for T {}

/// h2 (14px/600).
#[must_use]
pub fn h2(text: impl Into<SharedString>) -> Div {
    div()
        .text_size(px(typography::H2))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

/// h3: 11px uppercase muted section label (`margin 14/6`).
#[must_use]
pub fn h3(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    let text: SharedString = text.into();
    div()
        .mt(px(14.0))
        .mb(px(6.0))
        .text_size(px(typography::H3))
        .text_color(palette.muted.to_hsla())
        .font_weight(FontWeight::MEDIUM)
        .child(SharedString::from(text.to_uppercase()))
}

/// 11px muted text.
#[must_use]
pub fn muted(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    div()
        .text_size(px(11.0))
        .text_color(palette.muted.to_hsla())
        .child(text.into())
}

/// Semibold text.
#[must_use]
pub fn strong(text: impl Into<SharedString>) -> Div {
    div().font_weight(FontWeight::SEMIBOLD).child(text.into())
}

/// Mono code span.
#[must_use]
pub fn code(text: impl Into<SharedString>, palette: &StreamglassPalette, cx: &App) -> Div {
    div()
        .font_family(mono_font(cx))
        .text_size(px(11.0))
        .px(px(4.0))
        .rounded(px(4.0))
        .bg(palette.raised.to_hsla())
        .child(text.into())
}

/// `<label>Title<child/></label>` stacked, 11px label in `--text-secondary`.
#[must_use]
pub fn field(
    label: impl Into<SharedString>,
    child: impl IntoElement,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .min_w(px(0.0))
        .child(
            div()
                .text_size(px(11.0))
                .text_color(palette.text_secondary.to_hsla())
                .child(label.into()),
        )
        .child(child)
}

/// Pill chip (`.badge`, `.ds-chip`): fully rounded, 14% tone tint.
#[must_use]
pub fn pill(text: impl Into<SharedString>, tone: Color, palette: &StreamglassPalette) -> Div {
    div()
        .flex_none()
        .px(px(7.0))
        .py(px(1.0))
        .rounded(px(radii::PILL))
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tone.to_hsla())
        .bg(tone.mix(palette.bg, 14.0).to_hsla())
        .child(text.into())
}

/// Small rounded-rectangle status badge (4px radius, tone border + 10% tint).
#[must_use]
pub fn badge(text: impl Into<SharedString>, tone: Color, palette: &StreamglassPalette) -> Div {
    div()
        .flex_none()
        .px(px(6.0))
        .h(px(18.0))
        .flex()
        .items_center()
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(tone.mix(palette.line, 40.0).to_hsla())
        .bg(tone.mix(palette.bg, 10.0).to_hsla())
        .text_size(px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(tone.to_hsla())
        .child(text.into())
}

/// Chip: a [`pill`] (kept as the long-standing `ui::chip` name).
#[must_use]
pub fn chip(text: impl Into<SharedString>, tone: Color, palette: &StreamglassPalette) -> Div {
    pill(text, tone, palette)
}

/// `<kbd>` glyph box.
#[must_use]
pub fn kbd(text: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    div()
        .flex_none()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .border_1()
        .border_color(palette.line_strong.to_hsla())
        .bg(palette.input.to_hsla())
        .text_size(px(10.0))
        .text_color(palette.muted.to_hsla())
        .child(text.into())
}

/// Callout box (`Callout tone=info|warn`).
#[must_use]
pub fn callout(text: impl Into<SharedString>, tone: Color, palette: &StreamglassPalette) -> Div {
    div()
        .p(px(8.0))
        .rounded(px(radii::CALLOUT))
        .border_1()
        .border_color(tone.mix(palette.line, 45.0).to_hsla())
        .bg(tone.mix(palette.bg, 10.0).to_hsla())
        .text_size(px(11.5))
        .child(text.into())
}

/// Bordered card with 6px radius (custom-field cards, rule rows, settings panels).
#[must_use]
pub fn card(palette: &StreamglassPalette) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(px(10.0))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
}

/// Simple horizontal rule.
#[must_use]
pub fn divider(palette: &StreamglassPalette) -> Div {
    div().h(px(1.0)).w_full().bg(palette.line.to_hsla())
}

/// `Banner` (`F/banner.css`): 9% tone fill, 22% bottom border, 11px text, 6px 15px padding.
#[must_use]
pub fn banner(
    tone: BannerTone,
    message: impl Into<SharedString>,
    actions: Vec<AnyElement>,
    palette: &StreamglassPalette,
) -> Div {
    let glyph = match tone {
        BannerTone::Error => IconName::CircleAlert,
        BannerTone::Warn => IconName::TriangleAlert,
        BannerTone::Info => IconName::Info,
    };
    let tone_color = palette.banner_tone(tone);
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .py(px(metrics::BANNER_PADDING.0))
        .px(px(metrics::BANNER_PADDING.1))
        .bg(palette.banner_fill(tone).to_hsla())
        .border_b_1()
        .border_color(palette.banner_border(tone).to_hsla())
        .text_size(px(typography::BANNER))
        .child(icon(glyph, 14.0, tone_color))
        .child(div().flex_1().min_w_0().child(message.into()))
        .children(actions)
}

/// Muted empty-state block with an icon, a title and an optional detail line.
#[must_use]
pub fn empty_state(
    glyph: IconName,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p(px(32.0))
        .text_color(palette.muted.to_hsla())
        .child(icon(glyph, 28.0, palette.muted))
        .child(h2(title))
        .children(detail.map(|detail| div().text_size(px(typography::BASE)).child(detail)))
}

/// Section heading (`editor-section-heading h2`): title left, muted trailing content right.
#[must_use]
pub fn section_heading(
    title: impl Into<SharedString>,
    trailing: impl IntoElement,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            div()
                .text_size(px(typography::BASE))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(
            div()
                .text_color(palette.muted.to_hsla())
                .text_size(px(typography::H3))
                .child(trailing),
        )
}
