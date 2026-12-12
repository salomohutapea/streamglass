//! Signal design building blocks for the device sections: page headers, cards, stat tiles,
//! buttons, chips, segmented controls and table rows. Every piece takes the platform accent so
//! iOS reads blue and Android green, always next to an icon or a label, never by color alone.
//! Interactive pieces are keyboard focusable and show a focus ring.

use std::rc::Rc;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, RenderOnce, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled, Window, div,
};

use super::primitives::{TooltipText as _, focus_ring_shadow, icon};
use crate::theme::{
    ActiveStreamglassTheme, Color, Platform, PlatformAccent, StreamglassPalette, alpha, layout,
    radii, space, typography,
};

type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

/// Accent of the device in view, or the neutral accent outside the device app.
#[must_use]
pub fn current_accent(cx: &App) -> PlatformAccent {
    let palette = ActiveStreamglassTheme::palette(cx);
    palette.platform(crate::store(cx).read(cx).shell_platform())
}

/// Scrollable page body: one width, one padding and one gap for every device section.
#[must_use]
pub fn page() -> Div {
    div()
        .w_full()
        .max_w(px(layout::PAGE_MAX_WIDTH))
        .mx_auto()
        .min_h_full()
        .px(px(layout::PAGE_PAD_X))
        .pt(px(layout::PAGE_PAD_TOP))
        .pb(px(layout::PAGE_PAD_BOTTOM))
        .flex()
        .flex_col()
        .gap(px(layout::PAGE_GAP))
}

/// Page title, a plain-language line under it and the page's main actions. Actions wrap onto
/// the next line instead of covering the title in narrow windows.
#[must_use]
pub fn page_header(
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    actions: Vec<AnyElement>,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_end()
        .gap(px(layout::PAGE_GAP))
        .child(
            div()
                .flex_1()
                .min_w(px(240.))
                .flex()
                .flex_col()
                .gap(px(space::XS))
                .child(
                    div()
                        .text_size(px(typography::PAGE_TITLE))
                        .font_weight(FontWeight::BOLD)
                        .text_color(palette.text.to_hsla())
                        .truncate()
                        .child(title.into()),
                )
                .children(subtitle.map(|line| {
                    div()
                        .text_size(px(typography::PAGE_SUBTITLE))
                        .text_color(palette.text_secondary.to_hsla())
                        .child(line)
                })),
        )
        .when(!actions.is_empty(), |el| {
            el.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(space::SM))
                    .children(actions),
            )
        })
}

/// Surface card with a hairline border.
#[must_use]
pub fn card(palette: &StreamglassPalette) -> Div {
    div()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(space::XXL))
        .p(px(layout::CARD_PAD))
        .rounded(px(radii::CARD))
        .border_1()
        .border_color(palette.line.to_hsla())
        .bg(palette.panel.to_hsla())
}

/// Cards that sit side by side when there is room and stack when there is not.
#[must_use]
pub fn card_grid() -> Div {
    div().w_full().flex().flex_wrap().gap(px(layout::PAGE_GAP))
}

/// Columns of stacked cards that sit side by side when there is room and stack when there is
/// not. Cards keep their own height instead of stretching to the tallest neighbour.
#[must_use]
pub fn card_columns() -> Div {
    div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_start()
        .gap(px(layout::PAGE_GAP))
}

/// One column of [`card_columns`]: shares the width evenly and stacks its cards.
#[must_use]
pub fn card_column() -> Div {
    div()
        .min_w(px(layout::CARD_MIN_WIDTH))
        .flex_grow(1.)
        .flex_basis(px(layout::CARD_MIN_WIDTH))
        .flex()
        .flex_col()
        .gap(px(layout::PAGE_GAP))
}

/// A card that grows inside [`card_grid`] but never gets narrower than it can show.
#[must_use]
pub fn grid_card(palette: &StreamglassPalette) -> Div {
    card(palette)
        .flex_grow(1.)
        .flex_basis(px(layout::CARD_MIN_WIDTH))
        .min_w(px(layout::CARD_MIN_WIDTH))
}

/// Accent icon on a soft accent square.
#[must_use]
pub fn icon_chip(glyph: IconName, accent: &PlatformAccent) -> Div {
    div()
        .flex_none()
        .size(px(layout::ICON_CHIP))
        .rounded(px(radii::CONTROL))
        .flex()
        .items_center()
        .justify_center()
        .bg(accent.soft.to_hsla())
        .child(icon(glyph, 16., accent.accent))
}

fn header_row(
    glyph: IconName,
    text: Div,
    trailing: Option<AnyElement>,
    accent: &PlatformAccent,
) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(space::LG))
        .child(icon_chip(glyph, accent))
        .child(text.flex_1().min_w_0())
        .children(trailing.map(|t| div().flex_none().child(t)))
}

fn header_title(title: SharedString, palette: &StreamglassPalette) -> Div {
    div()
        .text_size(px(typography::CARD_TITLE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.text.to_hsla())
        .truncate()
        .child(title)
}

fn header_text(title: SharedString, palette: &StreamglassPalette) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(space::XXS))
        .child(header_title(title, palette))
}

/// Card title row: icon chip, title, an explanation that wraps, and trailing controls.
#[must_use]
pub fn card_header(
    glyph: IconName,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    trailing: Option<AnyElement>,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> Div {
    let text = header_text(title.into(), palette).children(detail.map(|line| {
        div()
            .text_size(px(typography::LABEL))
            .text_color(palette.text_secondary.to_hsla())
            .child(line)
    }));
    header_row(glyph, text, trailing, accent)
}

/// Card title row for something with a name and an identifier, such as an app: the identifier
/// stays on one line and the tooltip carries all of it.
#[must_use]
pub fn identity_header(
    glyph: IconName,
    name: impl Into<SharedString>,
    identifier: impl Into<SharedString>,
    trailing: Option<AnyElement>,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> Div {
    let name = name.into();
    let identifier = identifier.into();
    let text =
        header_text(name.clone(), palette).when(shows_identifier(&name, &identifier), |el| {
            el.child(
                div()
                    .id(SharedString::from(format!("identity-{identifier}")))
                    .truncate()
                    .whitespace_nowrap()
                    .text_size(px(typography::LABEL))
                    .text_color(palette.text_secondary.to_hsla())
                    .tooltip_text(identifier.clone())
                    .child(identifier),
            )
        });
    header_row(glyph, text, trailing, accent)
}

/// The identifier line is only useful when it says something the title does not.
fn shows_identifier(name: &str, identifier: &str) -> bool {
    !identifier.is_empty() && name != identifier
}

/// Dropdown trigger drawn like a secondary [`SignalButton`]; attach the menu with `dropdown_menu`.
#[must_use]
pub fn picker(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    glyph: Option<IconName>,
    cx: &App,
) -> Button {
    let palette = ActiveStreamglassTheme::palette(cx);
    Button::new(id)
        .label(label)
        .outline()
        .dropdown_caret(true)
        .h(px(layout::CONTROL_HEIGHT))
        .px(px(layout::CONTROL_PAD_X))
        .rounded(px(radii::CONTROL))
        .bg(palette.panel.to_hsla())
        .border_color(palette.line_strong.to_hsla())
        .text_size(px(typography::LABEL))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .when_some(glyph, |button, glyph| button.icon(glyph))
}

/// Single-line text field at the same height as a button, so a field and its action line up.
#[must_use]
pub fn text_field(state: &Entity<InputState>) -> Input {
    Styled::h(Input::new(state), px(layout::CONTROL_HEIGHT))
}

/// A titled group of controls inside a card: an accent bar and a clear heading above its
/// content, so related controls read as one block.
#[must_use]
pub fn group(
    text: impl Into<SharedString>,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
    content: impl IntoElement,
) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(space::LG))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(space::MD))
                .child(
                    div()
                        .flex_none()
                        .w(px(3.))
                        .h(px(14.))
                        .rounded_full()
                        .bg(accent.accent.to_hsla()),
                )
                .child(
                    div()
                        .text_size(px(typography::GROUP_TITLE))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text.to_hsla())
                        .child(text.into()),
                ),
        )
        .child(content)
}

/// A big number with its label and a short note.
#[must_use]
pub fn stat_tile(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    note: Option<SharedString>,
    value_color: Color,
    palette: &StreamglassPalette,
) -> Div {
    card(palette)
        .flex_grow(1.)
        .flex_basis(px(layout::STAT_MIN_WIDTH))
        .min_w(px(layout::STAT_MIN_WIDTH))
        .gap(px(space::XS))
        .child(
            div()
                .text_size(px(typography::LABEL))
                .text_color(palette.muted.to_hsla())
                .truncate()
                .child(label.into()),
        )
        .child(
            div()
                .text_size(px(typography::STAT))
                .font_weight(FontWeight::MEDIUM)
                .text_color(value_color.to_hsla())
                .truncate()
                .child(value.into()),
        )
        .children(note.map(|line| {
            div()
                .text_size(px(typography::CAPTION))
                .text_color(palette.text_secondary.to_hsla())
                .truncate()
                .child(line)
        }))
}

/// iOS or Android tag: platform icon plus its name, in the platform accent.
#[must_use]
pub fn platform_tag(platform: Platform, palette: &StreamglassPalette) -> Option<Div> {
    let glyph = match platform {
        Platform::Neutral => return None,
        Platform::Apple => IconName::Smartphone,
        Platform::Android => IconName::Bot,
    };
    let accent = palette.platform(platform);
    Some(
        div()
            .flex_none()
            .h(px(layout::CHIP_HEIGHT - 4.))
            .px(px(space::SM))
            .flex()
            .items_center()
            .gap(px(space::XS))
            .rounded(px(radii::CHIP))
            .bg(accent.soft.to_hsla())
            .text_color(accent.accent.to_hsla())
            .text_size(px(typography::CAPTION))
            .font_weight(FontWeight::SEMIBOLD)
            .child(icon(glyph, 12., accent.accent))
            .child(SharedString::from(platform.label())),
    )
}

/// Status dot with a label, so state never depends on color alone.
#[must_use]
pub fn status_label(
    text: impl Into<SharedString>,
    tone: Color,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(space::SM))
        .text_size(px(typography::LABEL))
        .text_color(palette.text_secondary.to_hsla())
        .child(
            div()
                .flex_none()
                .size(px(8.))
                .rounded_full()
                .bg(tone.to_hsla()),
        )
        .child(div().truncate().child(text.into()))
}

/// Status pill: a toned dot and a plain word on a soft tint, shown once per page.
#[must_use]
pub fn status_chip(
    text: impl Into<SharedString>,
    tone: Color,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex_none()
        .h(px(layout::CONTROL_HEIGHT))
        .px(px(layout::CHIP_PAD_X))
        .flex()
        .items_center()
        .gap(px(space::MD))
        .rounded(px(radii::CONTROL))
        .border_1()
        .border_color(tone.opacity(0.45).to_hsla())
        .bg(tone.opacity(0.12).to_hsla())
        .text_size(px(typography::LABEL))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.text.to_hsla())
        .child(
            div()
                .flex_none()
                .size(px(8.))
                .rounded_full()
                .bg(tone.to_hsla()),
        )
        .child(text.into())
}

/// Key and value on one line; long values wrap instead of overlapping.
#[must_use]
pub fn detail_row(
    key: impl Into<SharedString>,
    value: impl IntoElement,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .w_full()
        .flex()
        .items_start()
        .gap(px(space::LG))
        .child(
            div()
                .flex_none()
                .w(px(layout::DETAIL_KEY_WIDTH))
                .text_size(px(typography::LABEL))
                .text_color(palette.muted.to_hsla())
                .child(key.into()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(typography::LABEL))
                .text_color(palette.text.to_hsla())
                .child(value),
        )
}

/// How a [`SignalButton`] draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonStyle {
    #[default]
    Default,
    Primary,
    Danger,
    /// Borderless header tool; `selected` gives it the accent ring.
    Tool,
    /// Rounded filter chip; `selected` gives it the accent border.
    Chip,
}

/// Size, padding, corner and icon of a button style. Every control-height style shares one
/// spec, so primary, secondary, quiet and danger buttons always line up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ButtonSpec {
    pub height: f32,
    pub pad_x: f32,
    pub radius: f32,
    pub icon: f32,
}

impl ButtonSpec {
    const CONTROL: Self = Self {
        height: layout::CONTROL_HEIGHT,
        pad_x: layout::CONTROL_PAD_X,
        radius: radii::CONTROL,
        icon: layout::ICON,
    };
    const CHIP: Self = Self {
        height: layout::CHIP_HEIGHT,
        pad_x: layout::CHIP_PAD_X,
        radius: radii::CHIP,
        icon: layout::ICON_SM,
    };

    /// Width of a button that shows only an icon: a square of the button height.
    #[must_use]
    pub fn icon_only_width(self) -> f32 {
        self.height
    }
}

impl ButtonStyle {
    #[must_use]
    pub fn spec(self) -> ButtonSpec {
        match self {
            Self::Chip => ButtonSpec::CHIP,
            Self::Default | Self::Primary | Self::Danger | Self::Tool => ButtonSpec::CONTROL,
        }
    }
}

/// Button used across the device sections. Disabled buttons drop out of the tab order.
#[derive(IntoElement)]
pub struct SignalButton {
    id: ElementId,
    label: Option<SharedString>,
    glyph: Option<IconName>,
    tooltip: Option<SharedString>,
    style: ButtonStyle,
    selected: bool,
    enabled: bool,
    inert: bool,
    accent: Option<PlatformAccent>,
    on_click: Option<ClickHandler>,
}

impl SignalButton {
    #[must_use]
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            label: None,
            glyph: None,
            tooltip: None,
            style: ButtonStyle::Default,
            selected: false,
            enabled: true,
            inert: false,
            accent: None,
            on_click: None,
        }
    }

    #[must_use]
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    #[must_use]
    pub fn icon(mut self, glyph: IconName) -> Self {
        self.glyph = Some(glyph);
        self
    }

    /// Hover text; icon-only buttons need one so their purpose is never a guess.
    #[must_use]
    pub fn tooltip(mut self, text: impl Into<SharedString>) -> Self {
        self.tooltip = Some(text.into());
        self
    }

    #[must_use]
    pub fn style(mut self, style: ButtonStyle) -> Self {
        self.style = style;
        self
    }

    #[must_use]
    pub fn primary(self) -> Self {
        self.style(ButtonStyle::Primary)
    }

    #[must_use]
    pub fn danger(self) -> Self {
        self.style(ButtonStyle::Danger)
    }

    #[must_use]
    pub fn tool(self) -> Self {
        self.style(ButtonStyle::Tool)
    }

    #[must_use]
    pub fn chip(self) -> Self {
        self.style(ButtonStyle::Chip)
    }

    #[must_use]
    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    #[must_use]
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Full-contrast label that takes no clicks, hover or focus, such as the current place in a
    /// breadcrumb.
    #[must_use]
    pub fn inert(mut self, inert: bool) -> Self {
        self.inert = inert;
        self
    }

    #[must_use]
    pub fn accent(mut self, accent: PlatformAccent) -> Self {
        self.accent = Some(accent);
        self
    }

    #[must_use]
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for SignalButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = self.accent.unwrap_or_else(|| current_accent(cx));
        let (fill, border, ink) = match (self.style, self.selected) {
            (ButtonStyle::Primary, _) => (accent.accent, accent.accent, accent.on_accent),
            (ButtonStyle::Danger, _) => {
                (palette.panel, palette.danger.opacity(0.55), palette.danger)
            }
            (ButtonStyle::Tool, true) => (accent.soft, accent.accent, accent.accent),
            (ButtonStyle::Tool, false) => (
                Color::TRANSPARENT,
                Color::TRANSPARENT,
                palette.text_secondary,
            ),
            (ButtonStyle::Chip, true) => (accent.soft, accent.accent, accent.accent),
            (ButtonStyle::Chip, false) => {
                (palette.panel, palette.line_strong, palette.text_secondary)
            }
            (ButtonStyle::Default, true) => (accent.soft, accent.accent, accent.accent),
            (ButtonStyle::Default, false) => (palette.panel, palette.line_strong, palette.text),
        };
        let hover = match self.style {
            ButtonStyle::Primary => accent.accent.mix(palette.text, 88.0),
            ButtonStyle::Danger => palette.danger.opacity(0.12),
            _ if self.selected => accent.soft.mix(accent.accent, 85.0),
            ButtonStyle::Default | ButtonStyle::Chip => accent.soft,
            ButtonStyle::Tool => palette.hover,
        };
        let spec = self.style.spec();
        let icon_only = self.label.is_none();
        let enabled = self.enabled;
        let interactive = enabled && !self.inert;
        let ring = focus_ring_shadow(&palette);
        let on_click = self.on_click;
        let tooltip = self.tooltip;
        div()
            .id(self.id)
            .flex_none()
            .h(px(spec.height))
            .when_else(
                icon_only,
                |el| el.w(px(spec.icon_only_width())).justify_center(),
                |el| el.px(px(spec.pad_x)),
            )
            .flex()
            .items_center()
            .gap(px(space::SM))
            .rounded(px(spec.radius))
            .border_1()
            .border_color(border.to_hsla())
            .bg(fill.to_hsla())
            .text_size(px(typography::LABEL))
            .font_weight(FontWeight::MEDIUM)
            .text_color(ink.to_hsla())
            .when(!enabled, |el| el.opacity(alpha::DISABLED))
            .when(interactive, move |el| {
                el.cursor_pointer()
                    .tab_index(0)
                    .hover(move |s| s.bg(hover.to_hsla()))
                    .focus_visible(move |s| s.shadow(ring))
                    .when_some(on_click, |el, handler| {
                        el.on_click(move |event, window, cx| handler(event, window, cx))
                    })
            })
            .when_some(tooltip, |el, text| el.tooltip_text(text))
            .children(self.glyph.map(|g| icon(g, spec.icon, ink)))
            .children(self.label.map(|l| div().truncate().child(l)))
    }
}

/// One choice of a [`segmented`] control.
pub struct Segment {
    pub id: SharedString,
    pub label: SharedString,
    pub selected: bool,
    pub on_click: ClickHandler,
}

impl Segment {
    #[must_use]
    pub fn new(
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        selected: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            selected,
            on_click: Rc::new(on_click),
        }
    }
}

/// Pick one of a few choices. The track wraps when the window is narrow.
#[must_use]
pub fn segmented(
    segments: Vec<Segment>,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> Div {
    let ring = focus_ring_shadow(palette);
    div()
        .flex()
        .flex_wrap()
        .self_start()
        .max_w_full()
        .gap(px(space::XXS))
        .p(px(space::XXS))
        .rounded(px(radii::CONTROL + 1.))
        .bg(palette.raised.to_hsla())
        .border_1()
        .border_color(palette.line.to_hsla())
        .children(segments.into_iter().map(|segment| {
            let (fill, ink) = if segment.selected {
                (accent.accent, accent.on_accent)
            } else {
                (Color::TRANSPARENT, palette.text_secondary)
            };
            let hover = if segment.selected {
                accent.accent
            } else {
                palette.hover
            };
            let handler = segment.on_click.clone();
            let ring = ring.clone();
            div()
                .id(ElementId::Name(segment.id))
                .h(px(layout::CHIP_HEIGHT))
                .px(px(layout::CHIP_PAD_X))
                .flex()
                .items_center()
                .rounded(px(radii::CHIP))
                .bg(fill.to_hsla())
                .text_color(ink.to_hsla())
                .text_size(px(typography::LABEL))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .tab_index(0)
                .hover(move |s| s.bg(hover.to_hsla()))
                .focus_visible(move |s| s.shadow(ring))
                .on_click(move |event, window, cx| handler(event, window, cx))
                .child(div().truncate().child(segment.label))
        }))
}

/// Switch for an on or off setting, with its label to the left.
#[must_use]
pub fn switch_row(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    detail: Option<SharedString>,
    on: bool,
    enabled: bool,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
    on_toggle: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let ring = focus_ring_shadow(palette);
    let track = if on {
        accent.accent
    } else {
        palette.line_strong
    };
    let knob = if on { accent.on_accent } else { palette.panel };
    div()
        .id(id)
        .w_full()
        .flex()
        .items_center()
        .gap(px(space::LG))
        .py(px(space::XS))
        .rounded(px(radii::CONTROL))
        .when(!enabled, |el| el.opacity(alpha::DISABLED))
        .when(enabled, move |el| {
            el.cursor_pointer()
                .tab_index(0)
                .focus_visible(move |s| s.shadow(ring))
                .on_click(move |_, window, cx| on_toggle(!on, window, cx))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(
                    div()
                        .text_size(px(typography::BODY))
                        .text_color(palette.text.to_hsla())
                        .child(label.into()),
                )
                .children(detail.map(|line| {
                    div()
                        .text_size(px(typography::CAPTION))
                        .text_color(palette.muted.to_hsla())
                        .child(line)
                })),
        )
        .child(
            div()
                .flex_none()
                .w(px(32.))
                .h(px(18.))
                .p(px(2.))
                .rounded_full()
                .bg(track.to_hsla())
                .flex()
                .when(on, |el| el.justify_end())
                .child(
                    div()
                        .size(px(14.))
                        .rounded_full()
                        .bg(knob.to_hsla())
                        .border_1()
                        .border_color(palette.line_strong.to_hsla()),
                ),
        )
        .child(
            div()
                .flex_none()
                .w(px(24.))
                .text_size(px(typography::CAPTION))
                .text_color(palette.muted.to_hsla())
                .child(SharedString::from(if on { "On" } else { "Off" })),
        )
}

/// Column headings of a [`table_row`] list. `widths` are fixed columns; `None` grows.
#[must_use]
pub fn table_head(columns: &[(&'static str, Option<f32>)], palette: &StreamglassPalette) -> Div {
    div()
        .w_full()
        .h(px(layout::TABLE_HEAD_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .gap(px(space::LG))
        .px(px(space::LG))
        .border_b_1()
        .border_color(palette.line.to_hsla())
        .text_size(px(typography::RAIL_GROUP))
        .font_weight(FontWeight::MEDIUM)
        .text_color(palette.muted.to_hsla())
        .children(
            columns
                .iter()
                .map(|(title, width)| column(*width).child(SharedString::from(*title))),
        )
}

/// One table row; cells follow [`table_head`]'s widths and truncate instead of overlapping.
#[must_use]
pub fn table_row(
    id: impl Into<ElementId>,
    cells: Vec<(AnyElement, Option<f32>)>,
    selected: bool,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    let hover = palette.hover;
    div()
        .id(id)
        .w_full()
        .min_h(px(layout::TABLE_ROW_HEIGHT))
        .flex()
        .items_center()
        .gap(px(space::LG))
        .px(px(space::LG))
        .border_b_1()
        .border_color(palette.line_subtle.to_hsla())
        .text_size(px(typography::LABEL))
        .when_else(
            selected,
            |el| {
                el.bg(accent.soft.to_hsla())
                    .border_l_2()
                    .border_color(accent.accent.to_hsla())
            },
            |el| el.hover(move |s| s.bg(hover.to_hsla())),
        )
        .children(
            cells
                .into_iter()
                .map(|(cell, width)| column(width).child(cell)),
        )
}

fn column(width: Option<f32>) -> Div {
    match width {
        Some(w) => div().flex_none().w(px(w)).min_w_0().overflow_hidden(),
        None => div().flex_1().min_w_0().overflow_hidden(),
    }
}

/// Empty or waiting state inside a section, with an optional next step.
#[must_use]
pub fn notice(
    glyph: IconName,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    action: Option<AnyElement>,
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> Div {
    card(palette)
        .flex_grow(1.)
        .items_center()
        .justify_center()
        .gap(px(space::MD))
        .py(px(space::XXXL + space::MD))
        .text_center()
        .child(icon_chip(glyph, accent))
        .child(
            div()
                .text_size(px(typography::CARD_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text.to_hsla())
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(420.))
                .text_size(px(typography::LABEL))
                .text_color(palette.text_secondary.to_hsla())
                .child(body.into()),
        )
        .children(action.map(|a| div().pt(px(space::SM)).child(a)))
}

/// Wraps children in a row that wraps instead of overflowing.
#[must_use]
pub fn wrap_row() -> Div {
    div().flex().flex_wrap().items_center().gap(px(space::MD))
}

#[cfg(test)]
mod tests {
    #[test]
    fn identifier_hidden_when_it_repeats_the_title() {
        assert!(!super::shows_identifier(
            "com.example.app",
            "com.example.app"
        ));
        assert!(!super::shows_identifier("Maps", ""));
        assert!(super::shows_identifier("Maps", "com.example.maps"));
    }

    use super::*;

    const CONTROL_STYLES: [ButtonStyle; 4] = [
        ButtonStyle::Default,
        ButtonStyle::Primary,
        ButtonStyle::Danger,
        ButtonStyle::Tool,
    ];

    #[test]
    fn primary_secondary_quiet_and_danger_buttons_share_one_spec() {
        let first = CONTROL_STYLES[0].spec();
        for style in CONTROL_STYLES {
            assert_eq!(
                style.spec(),
                first,
                "{style:?} differs from the control spec"
            );
        }
    }

    #[test]
    fn chips_are_the_only_compact_style_and_keep_the_same_proportions() {
        let control = ButtonStyle::Default.spec();
        let chip = ButtonStyle::Chip.spec();
        assert!(chip.height < control.height);
        assert!(chip.pad_x <= control.pad_x);
        assert!(chip.icon <= control.icon);
        assert!(chip.radius <= control.radius);
    }

    #[test]
    fn icon_only_buttons_are_square() {
        for style in [ButtonStyle::Tool, ButtonStyle::Chip] {
            let spec = style.spec();
            assert_eq!(spec.icon_only_width(), spec.height);
        }
    }

    #[test]
    fn the_control_spec_matches_the_theme_tokens() {
        let spec = ButtonStyle::Primary.spec();
        assert_eq!(spec.height, layout::CONTROL_HEIGHT);
        assert_eq!(spec.pad_x, layout::CONTROL_PAD_X);
        assert_eq!(spec.radius, radii::CONTROL);
        assert_eq!(spec.icon, layout::ICON);
    }

    #[test]
    fn an_icon_and_its_label_fit_inside_the_button() {
        for style in CONTROL_STYLES.into_iter().chain([ButtonStyle::Chip]) {
            let spec = style.spec();
            assert!(spec.icon + 2.0 * space::XS <= spec.height);
        }
    }
}
