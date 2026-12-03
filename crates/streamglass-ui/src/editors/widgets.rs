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

use crate::components::{aux_window_header_with_right, motion, window_header_frame};

use crate::theme::{
    ActiveStreamglassTheme, BannerTone, BreakpointStage, StreamglassPalette, metrics, radii,
    typography,
};

/// Monospace family for code-like text (URL patterns, flow ids, headers).
pub fn mono_font(cx: &App) -> SharedString {
    cx.try_global::<ActiveStreamglassTheme>()
        .map(|theme| theme.mono_font)
        .unwrap_or(typography::MONO_FONT_FALLBACK)
        .into()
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

fn stage_icon(stage: BreakpointStage) -> IconName {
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
        .gap(px(3.0))
        .px(px(if compact { 3.0 } else { 6.0 }))
        .h(px(18.0))
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(Hsla::from(palette.stage_border(kind)))
        .bg(Hsla::from(palette.stage_fill(kind)))
        .text_color(color)
        .text_size(px(typography::BADGE))
        .child(Icon::new(stage_icon(kind)).size(px(11.0)).text_color(color));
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
/// matching Electron's rule-editor header where the "applies to all devices" globe sits ~15px
/// beside the title instead of at the far edge.
pub fn window_header_inline(
    title: impl Into<SharedString>,
    trailing: impl IntoElement,
    palette: &StreamglassPalette,
) -> Stateful<Div> {
    window_header_frame("window-header", metrics::WINDOW_HEADER_HEIGHT, palette)
        .gap(px(15.0))
        .pr(px(16.0))
        .child(
            div()
                .text_size(px(typography::WINDOW_HEADER_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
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
    let icon = match tone {
        BannerTone::Error => IconName::CircleAlert,
        BannerTone::Warn => IconName::TriangleAlert,
        BannerTone::Info => IconName::Info,
    };
    let tone_color: Hsla = palette.banner_tone(tone).into();
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .py(px(metrics::BANNER_PADDING.0))
        .px(px(metrics::BANNER_PADDING.1))
        .bg(Hsla::from(palette.banner_fill(tone)))
        .border_b_1()
        .border_color(Hsla::from(palette.banner_border(tone)))
        .text_size(px(typography::BANNER))
        .child(Icon::new(icon).size(px(14.0)).text_color(tone_color))
        .child(div().flex_1().min_w_0().child(message.into()))
        .children(actions)
}

/// A labelled form control (`<label>Name<input/></label>`): 12px primary-text label, 7px gap to
/// the control (Electron's label sits ~7px above a 30px input).
pub fn field(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    palette: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(7.0))
        .min_w_0()
        .child(
            div()
                .text_size(px(typography::BASE))
                .text_color(Hsla::from(palette.text))
                .child(label.into()),
        )
        .child(control)
}

/// Electron's `input`/`select` frame: a visible 1px `--line-strong` border on the input fill, so
/// control edges stay readable on the panel. The focus ring (`ring`) is applied by the input
/// itself after this refinement.
pub fn bordered_input(input: Input, palette: &StreamglassPalette) -> Input {
    input
        .border_color(Hsla::from(palette.line_strong))
        .bg(Hsla::from(palette.input))
}

/// Section heading (`editor-section-heading h2`).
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
                .text_color(Hsla::from(palette.muted))
                .text_size(px(typography::H3))
                .child(trailing),
        )
}

/// Footer bar (`editor-window-footer`): actions aligned right.
pub fn footer(palette: &StreamglassPalette) -> Div {
    crate::components::prevent_window_drag(div())
        .flex_none()
        .flex()
        .items_center()
        .justify_end()
        .gap(px(8.0))
        .px(px(16.0))
        .py(px(10.0))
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

/// Muted empty-state block (`.rule-empty`): a dim icon over a muted 12px paragraph with a gentle
/// entrance (reduced-motion safe through [`motion`]).
pub fn empty_state(
    icon: IconName,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    palette: &StreamglassPalette,
) -> impl IntoElement {
    let muted: Hsla = palette.muted.into();
    motion::fade_slide_up(
        div()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .p(px(48.0))
            .text_color(muted)
            .text_size(px(typography::BASE))
            .child(
                Icon::new(icon)
                    .size(px(30.0))
                    .text_color(muted.opacity(0.7)),
            )
            .child(div().text_center().child(title.into()))
            .children(detail.map(|detail| div().text_center().child(detail))),
        "editor-empty-state",
        6.0,
        260,
    )
}
