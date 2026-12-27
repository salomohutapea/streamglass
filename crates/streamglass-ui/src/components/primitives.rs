//! Token-driven visual primitives shared by every window.
//!
//! Every helper takes the active [`StreamglassPalette`] so the same tokens as the Electron
//! renderer (`style.css`, `lab.css`, `aux-window.css`) are used in both themes. Nothing here owns
//! state.

use std::rc::Rc;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    AnyElement, App, BoxShadow, ClickEvent, Div, ElementId, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, RenderOnce, Role, SharedString, Stateful,
    StatefulInteractiveElement, Styled as _, Window, div, point,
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
        .h(px(metrics::BADGE_HEIGHT))
        .px(px(space::MD))
        .rounded(px(radii::PILL))
        .whitespace_nowrap()
        .text_size(px(typography::BADGE))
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
        .h(px(metrics::BADGE_HEIGHT))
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
        .text_size(px(typography::BADGE))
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

/// Make a button-like element keyboard-focusable (`tab_index(0)`), expose `Role::Button`, and
/// show a [`focus_ring_shadow`] on keyboard navigation while preventing mouse clicks from focusing
/// it or showing the focus ring.
#[must_use]
pub fn focusable_button<E: StatefulInteractiveElement>(
    element: E,
    palette: &StreamglassPalette,
) -> E {
    let palette = *palette;
    element
        .role(Role::Button)
        .tab_index(0)
        .on_any_mouse_down(|_, window, _| window.prevent_default())
        .focus_visible(move |style| style.shadow(focus_ring_shadow(&palette)))
}

/// Variant of [`focusable_button`] using [`focus_ring_inset_shadow`] for elements inside
/// clipping containers.
#[must_use]
pub fn focusable_button_inset<E: StatefulInteractiveElement>(
    element: E,
    palette: &StreamglassPalette,
) -> E {
    let palette = *palette;
    element
        .role(Role::Button)
        .tab_index(0)
        .on_any_mouse_down(|_, window, _| window.prevent_default())
        .focus_visible(move |style| style.shadow(focus_ring_inset_shadow(&palette)))
}

/// Shared square icon button with button role, accessible label, hover/active states, and a
/// keyboard-only focus ring.
#[must_use]
pub fn icon_button(
    id: impl Into<ElementId>,
    glyph: IconName,
    button_size: f32,
    icon_size: f32,
    color: Color,
    aria_label: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    icon_button_with_hover(
        id,
        glyph,
        button_size,
        icon_size,
        color,
        palette.hover.to_hsla(),
        aria_label,
        palette,
    )
}

/// [`icon_button`] with its own hover fill. An element takes one hover style (GPUI asserts on a
/// second), so callers cannot add theirs afterwards.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn icon_button_with_hover(
    id: impl Into<ElementId>,
    glyph: IconName,
    button_size: f32,
    icon_size: f32,
    color: Color,
    hover: gpui_kit::Hsla,
    aria_label: impl Into<SharedString>,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let active = palette.selection.to_hsla();
    focusable_button(
        div()
            .id(id)
            .aria_label(aria_label)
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

/// Shared keyboard-accessible disclosure header with an animated rotating chevron, button role,
/// and `aria_expanded` state. Implements [`IntoElement`] via [`RenderOnce`] so callers do not need
/// to thread `&mut Window` through helper functions.
#[derive(IntoElement)]
pub struct DisclosureHeader {
    id: ElementId,
    label: SharedString,
    open: bool,
    palette: StreamglassPalette,
    on_toggle: Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>,
}

impl RenderOnce for DisclosureHeader {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hover_fill = self.palette.hover.to_hsla();
        let hover_text = self.palette.text.to_hsla();
        let chevron = super::motion::rotating_chevron(
            (self.id.clone(), "chevron"),
            self.open,
            metrics::ICON_SM,
            self.palette.muted,
            window,
            cx,
        );
        let on_toggle = self.on_toggle;
        focusable_button(
            div()
                .id(self.id)
                .aria_label(self.label.clone())
                .aria_expanded(self.open)
                .flex()
                .items_center()
                .gap(px(space::XS))
                .py(px(space::XS))
                .pl(px(space::XS))
                .pr(px(space::SM))
                .rounded(px(radii::BADGE))
                .cursor_pointer()
                .text_color(self.palette.text_secondary.to_hsla())
                .hover(move |s| s.text_color(hover_text).bg(hover_fill))
                .child(chevron)
                .child(self.label)
                .on_click(move |ev, window, cx| on_toggle(ev, window, cx)),
            &self.palette,
        )
    }
}

/// Create a shared focusable disclosure header (Enter/Space toggles, exposes expanded state,
/// rotates its chevron smoothly over 120ms).
#[must_use]
pub fn disclosure_header(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    open: bool,
    palette: &StreamglassPalette,
    on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> DisclosureHeader {
    DisclosureHeader {
        id: id.into(),
        label: label.into(),
        open,
        palette: *palette,
        on_toggle: Rc::new(on_toggle),
    }
}

/// Loading placeholder block (`width` x `height`, fully rounded corners at `radius`).
#[must_use]
pub fn skeleton(width: f32, height: f32, radius: f32, palette: &StreamglassPalette) -> Div {
    div()
        .flex_none()
        .w(px(width))
        .h(px(height))
        .rounded(px(radius))
        .bg(palette.muted.opacity(alpha::SKELETON_PEAK).to_hsla())
}

/// Opacity for a disabled control's content ([`alpha::DISABLED`]).
#[must_use]
pub const fn disabled_opacity() -> f32 {
    alpha::DISABLED
}
