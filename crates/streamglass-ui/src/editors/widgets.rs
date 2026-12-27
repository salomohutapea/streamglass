//! Small presentational helpers shared by the editing windows (window header, banners, stage
//! badges, labelled fields). Tokens come from [`crate::theme`]; nothing here owns state.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::input::Input;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    MouseButton, ParentElement as _, SharedString, Stateful, Styled as _, div,
};

use crate::components::{self, aux_window_header_with_right, motion, window_header_frame};

use crate::theme::{
    BannerTone, BreakpointStage, Color, StreamglassPalette, metrics, motion as theme_motion, radii,
    space, typography,
};

/// Monospace family for code-like text (URL patterns, flow ids, headers).
pub fn mono_font(cx: &App) -> SharedString {
    components::mono_font(cx)
}

/// Method color that maintains contrast on a selected row (`palette.selection`).
pub(super) fn method_color_selected(palette: &StreamglassPalette, method: &str) -> Color {
    palette.method_color_selected(method)
}

/// Engine stage string (`request` / `response` / `event`) to the themed stage.
pub fn stage_of(stage: &str) -> BreakpointStage {
    match stage {
        "event" => BreakpointStage::Event,
        "response" => BreakpointStage::Response,
        _ => BreakpointStage::Request,
    }
}

/// `stageLabel`: "SSE event", "Response" or "Request".
pub fn stage_label(stage: &str) -> &'static str {
    match stage {
        "event" => "SSE event",
        "response" => "Response",
        _ => "Request",
    }
}

pub(super) fn stage_icon(stage: BreakpointStage) -> IconName {
    match stage {
        BreakpointStage::Request => IconName::ArrowUpRight,
        BreakpointStage::Response => IconName::ArrowDownLeft,
        BreakpointStage::Event => IconName::Radio,
    }
}

/// `StageBadge`: outgoing request ↗, incoming response ↙, streamed SSE event (radio), each in
/// its stage color with a 12% fill and a 45% border. `compact` shows only the icon.
pub fn stage_badge(stage: &str, compact: bool, palette: &StreamglassPalette) -> Div {
    let kind = stage_of(stage);
    let color: Hsla = palette.stage_color(kind).into();
    let badge = div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(space::XS))
        .px(px(if compact { space::XS } else { space::SM }))
        .h(px(metrics::BADGE_HEIGHT))
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(Hsla::from(palette.stage_border(kind)))
        .bg(Hsla::from(palette.stage_fill(kind)))
        .text_color(color)
        .text_size(px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .child(Icon::new(stage_icon(kind)).size(px(11.0)).text_color(color));
    if compact {
        badge
    } else {
        badge.child(SharedString::from(stage_label(stage)))
    }
}

/// [`stage_badge`] variant with opaque `panel` backing so contrast holds on a selected row.
#[allow(dead_code)]
pub fn stage_badge_selected(stage: &str, compact: bool, palette: &StreamglassPalette) -> Div {
    let kind = stage_of(stage);
    let color: Hsla = palette.stage_color(kind).into();
    let badge = div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(space::XS))
        .px(px(if compact { space::XS } else { space::SM }))
        .h(px(metrics::BADGE_HEIGHT))
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(Hsla::from(palette.stage_border(kind)))
        .bg(Hsla::from(
            palette.stage_color(kind).mix(palette.panel, 12.0),
        ))
        .text_color(color)
        .text_size(px(typography::BADGE))
        .font_weight(FontWeight::SEMIBOLD)
        .child(
            Icon::new(stage_icon(kind))
                .size(px(metrics::ICON_SM))
                .text_color(color),
        );
    if compact {
        badge
    } else {
        badge.child(SharedString::from(stage_label(stage)))
    }
}

/// The `window-header` strip (46px, full-header drag region, double-click zoom, title inset past
/// the traffic lights) with `right` pinned to the far edge. Used by the Paused window, where the
/// "N paused" summary is right-aligned in Electron too.
pub fn window_header(
    title: impl Into<SharedString>,
    right: impl IntoElement,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    aux_window_header_with_right(title, right, palette)
}

/// `window-header` with the trailing element right after the title (`Breakpoint rules ⊕`),
/// matching Electron's rule-editor header where the "applies to all devices" globe sits beside
/// the title instead of at the far edge.
pub fn window_header_inline(
    title: impl Into<SharedString>,
    trailing: impl IntoElement,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    window_header_frame("window-header", metrics::WINDOW_HEADER_HEIGHT, palette)
        .gap(px(space::LG))
        .pr(px(space::XL))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(typography::WINDOW_HEADER_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(space::MD))
                .text_color(Hsla::from(palette.muted))
                .child(trailing),
        )
}

/// `Banner` (`F/banner.css`): 9% tone fill, 22% bottom border, 11px text, 6px 15px padding.
pub fn banner(
    tone: BannerTone,
    message: impl Into<SharedString>,
    actions: Vec<AnyElement>,
    palette: &StreamglassPalette,
) -> Div {
    components::banner(tone, message, actions, palette)
}

/// A labelled form control (`<label>Name<input/></label>`): 12px medium secondary-text label
/// with 6px spacing above the control.
pub fn field(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(space::SM))
        .min_w_0()
        .child(
            div()
                .text_size(px(typography::BASE))
                .font_weight(FontWeight::MEDIUM)
                .text_color(Hsla::from(palette.text_secondary))
                .child(label.into()),
        )
        .child(control)
}

/// Inline validation error shown immediately beneath an invalid form control.
pub(super) fn field_error(message: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    let danger: Hsla = palette.danger.into();
    div()
        .flex()
        .items_center()
        .gap(px(space::XS))
        .text_size(px(typography::H3))
        .text_color(danger)
        .child(
            Icon::new(IconName::CircleAlert)
                .size(px(12.0))
                .text_color(danger),
        )
        .child(div().min_w_0().child(message.into()))
}

/// Subtle muted helper text beneath a form control.
pub(super) fn field_hint(message: impl Into<SharedString>, palette: &StreamglassPalette) -> Div {
    div()
        .text_size(px(typography::H3))
        .text_color(Hsla::from(palette.muted))
        .child(message.into())
}

/// Electron's `input`/`select` frame: a visible 1px `--line-strong` border on the input fill, so
/// control edges stay readable on the panel. The focus ring (`ring`) is applied by the input
/// itself after this refinement.
pub fn bordered_input(input: Input, palette: &StreamglassPalette) -> Input {
    bordered_input_invalid(input, false, palette)
}

/// [`bordered_input`] with an optional invalid-state danger border.
pub(super) fn bordered_input_invalid(
    input: Input,
    invalid: bool,
    palette: &StreamglassPalette,
) -> Input {
    let border = if invalid {
        palette.danger
    } else {
        palette.control_border
    };
    input
        .border_color(Hsla::from(border))
        .bg(Hsla::from(palette.input))
}

/// Section heading (`editor-section-heading h2`).
pub fn section_heading(
    title: impl Into<SharedString>,
    trailing: impl IntoElement,
    palette: &StreamglassPalette,
) -> Div {
    components::section_heading(title, trailing, palette)
}

/// Framed segmented-control container shared by mode toggles (Body raw/decoded, Headers table/JSON).
pub(super) fn segmented_frame(palette: &StreamglassPalette) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(space::XXS))
        .p(px(space::XXS))
        .rounded(px(radii::BUTTON))
        .border_1()
        .border_color(Hsla::from(palette.line))
        .bg(Hsla::from(palette.raised))
}

/// Footer bar (`editor-window-footer`): actions aligned right.
pub fn footer(palette: &StreamglassPalette) -> Div {
    crate::components::prevent_window_drag(div())
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(space::MD))
        .px(px(space::XL))
        .py(px(space::MD))
        .border_t_1()
        .border_color(Hsla::from(palette.line))
        .bg(Hsla::from(palette.sidebar))
}

/// Wrapper that keeps mouse-downs on an inner control (checkbox, icon button) from starting a
/// row click or drag on the row behind it.
pub fn isolate(child: impl IntoElement) -> Div {
    div()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(child)
}

/// True for the second click of a mouse double-click.
pub fn is_double_click(event: &ClickEvent) -> bool {
    match event {
        ClickEvent::Mouse(mouse) => mouse.up.click_count >= 2,
        _ => false,
    }
}

/// Muted empty-state block (`.rule-empty`): a framed icon over a semibold title and optional
/// muted detail line with a quick fade-in (reduced-motion safe through [`motion`]).
pub fn empty_state(
    icon: IconName,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    palette: &StreamglassPalette,
) -> impl IntoElement {
    let title: SharedString = title.into();
    let muted: Hsla = palette.muted.into();
    let anim_id = SharedString::from(format!("editor-empty-state-{title}"));
    motion::fade_in(
        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(space::MD))
            .p(px(space::XXXL))
            .text_color(muted)
            .text_size(px(typography::BASE))
            .child(
                div()
                    .size(px(44.0))
                    .mb(px(space::XS))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radii::PILL))
                    .bg(Hsla::from(palette.raised))
                    .border_1()
                    .border_color(Hsla::from(palette.line))
                    .child(Icon::new(icon).size(px(20.0)).text_color(muted)),
            )
            .child(
                div()
                    .text_center()
                    .text_size(px(typography::H2))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Hsla::from(palette.text_secondary))
                    .child(title),
            )
            .children(detail.map(|detail| {
                div()
                    .max_w(px(320.0))
                    .text_center()
                    .text_size(px(typography::BASE))
                    .text_color(muted)
                    .child(detail)
            })),
        anim_id,
        theme_motion::CONTENT_SWAP_MS,
    )
}
