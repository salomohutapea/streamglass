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
    Animation, AnyElement, App, BoxShadow, Div, ElementId, FontWeight, InteractiveElement,
    IntoElement, ParentElement as _, SharedString, Stateful, StatefulInteractiveElement,
    Styled as _, div, point,
};

use crate::theme::{
    ActiveStreamglassTheme, BannerTone, Color, StreamglassPalette, alpha, metrics, radii, space,
    typography,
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
        .mt(px(space::LG))
        .mb(px(space::SM))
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
        .px(px(space::XS))
        // Optical 1px: keeps inline code from touching the line box above/below.
        .py(px(1.0))
        .rounded(px(radii::BADGE))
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
        .gap(px(space::XS))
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
        .flex()
        .items_center()
        // Fixed height (badge is 18) keeps pills on one baseline next to badges and buttons.
        .h(px(16.0))
        .px(px(space::MD))
        .rounded(px(radii::PILL))
        .whitespace_nowrap()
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
        .px(px(space::SM))
        .h(px(18.0))
        .flex()
        .items_center()
        .whitespace_nowrap()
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
        .flex()
        .items_center()
        .justify_center()
        // Square-ish single-glyph keys (⌘, ⇧, K) instead of a sliver; wider text grows past it.
        .min_w(px(18.0))
        .h(px(18.0))
        .px(px(space::XS))
        .whitespace_nowrap()
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(palette.line_strong.to_hsla())
        .bg(palette.input.to_hsla())
        .text_size(px(10.0))
        .text_color(palette.text_secondary.to_hsla())
        .child(text.into())
}

/// Callout box (`Callout tone=info|warn`).
#[must_use]
pub fn callout(text: impl Into<SharedString>, tone: Color, palette: &StreamglassPalette) -> Div {
    div()
        .px(px(space::LG))
        .py(px(space::MD))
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
        .gap(px(space::SM))
        .p(px(space::LG))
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
        .gap(px(space::MD))
        .py(px(metrics::BANNER_PADDING.0))
        .px(px(metrics::BANNER_PADDING.1))
        .bg(palette.banner_fill(tone).to_hsla())
        .border_b_1()
        .border_color(palette.banner_border(tone).to_hsla())
        .text_size(px(typography::BANNER))
        .child(div().flex_none().child(icon(glyph, 14.0, tone_color)))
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
        .gap(px(space::MD))
        .p(px(space::XXXL + space::MD))
        .text_center()
        .text_color(palette.muted.to_hsla())
        .child(icon(glyph, 28.0, palette.muted))
        // Title reads as primary content against the muted detail line.
        .child(h2(title).text_color(palette.text_secondary.to_hsla()))
        .children(detail.map(|detail| {
            div()
                .max_w(px(360.0))
                .text_size(px(typography::BASE))
                .child(detail)
        }))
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
        .gap(px(space::MD))
        .child(
            div()
                .min_w_0()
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

/// Keyboard focus ring as a box-shadow (2px spread, no layout shift). Use it with
/// `.focus_visible(|s| s.shadow(focus_ring_shadow(&palette)))` on any focusable element.
#[must_use]
pub fn focus_ring_shadow(palette: &StreamglassPalette) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: palette.focus_ring().to_hsla(),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
        inset: false,
    }]
}

/// Inset keyboard focus ring for elements inside clipping/scrolling bars (such as tab strips
/// or table headers) where an outward shadow would be clipped.
#[must_use]
pub fn focus_ring_inset_shadow(palette: &StreamglassPalette) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: palette.focus_ring().to_hsla(),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
        inset: true,
    }]
}

/// Make a button-like element keyboard-focusable (`tab_index(0)`) with a visible
/// [`focus_ring_shadow`] on keyboard navigation, while preventing mouse clicks from focusing it
/// or showing the focus ring.
#[must_use]
pub fn focusable_button<E: InteractiveElement>(element: E, palette: &StreamglassPalette) -> E {
    let palette = *palette;
    element
        .tab_index(0)
        .on_any_mouse_down(|_, window, _| window.prevent_default())
        .focus_visible(move |style| style.shadow(focus_ring_shadow(&palette)))
}

/// Variant of [`focusable_button`] using [`focus_ring_inset_shadow`] for elements inside
/// clipping containers.
#[must_use]
pub fn focusable_button_inset<E: InteractiveElement>(
    element: E,
    palette: &StreamglassPalette,
) -> E {
    let palette = *palette;
    element
        .tab_index(0)
        .on_any_mouse_down(|_, window, _| window.prevent_default())
        .focus_visible(move |style| style.shadow(focus_ring_inset_shadow(&palette)))
}

/// Shared square icon button with hover/active states and a keyboard-only focus ring.
#[must_use]
pub fn icon_button(
    id: impl Into<ElementId>,
    glyph: IconName,
    button_size: f32,
    icon_size: f32,
    color: Color,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let hover = palette.hover.to_hsla();
    let active = palette.selection.to_hsla();
    focusable_button(
        div()
            .id(id)
            .size(px(button_size))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(radii::BUTTON))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .active(move |s| s.bg(active))
            .child(icon(glyph, icon_size, color)),
        palette,
    )
}

/// Loading placeholder block (`width` x `height`, fully rounded corners at `radius`). Static; wrap
/// with [`skeleton_pulse`] when it should breathe.
#[must_use]
pub fn skeleton(width: f32, height: f32, radius: f32, palette: &StreamglassPalette) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .h(px(height))
        .rounded(px(radius))
        .bg(palette.muted.opacity(alpha::SKELETON_PEAK).to_hsla())
}

/// Breathing skeleton block. Pulses only while the app is foreground and not reduced-motion (see
/// [`super::motion::pulse`]); otherwise it renders as a static block. `id` must be unique per
/// placeholder on screen.
#[must_use]
pub fn skeleton_pulse(
    id: impl Into<gpui_kit::ElementId>,
    width: f32,
    height: f32,
    radius: f32,
    palette: &StreamglassPalette,
) -> AnyElement {
    super::motion::pulse(
        skeleton(width, height, radius, palette),
        id,
        Animation::new(std::time::Duration::from_millis(
            crate::theme::motion::SSE_PULSE_MS,
        )),
        0.0,
        |el, d| {
            // Triangle wave 0 -> 1 -> 0 so the loop has no seam.
            let wave = 1.0 - (2.0 * d - 1.0).abs();
            el.opacity(0.45 + 0.55 * wave)
        },
    )
}

/// Opacity for a disabled control's content ([`alpha::DISABLED`]).
#[must_use]
pub const fn disabled_opacity() -> f32 {
    alpha::DISABLED
}
