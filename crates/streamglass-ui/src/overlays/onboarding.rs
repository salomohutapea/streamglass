//! Welcome tour (`Onboarding.tsx`, `onboarding.css`, spec §3.J).
//!
//! 640px dialog: "N / 5" with "Skip tour", a 200px animated stage, title/text/note, interactive
//! dots and Back / Next. The last slide has "Start" and "Show me around" (opens the
//! walkthrough). ←/→ step, Enter runs the primary button, Esc / Skip / backdrop close. Closing
//! in any way marks `prefs.onboarding_done` and persists preferences. The Tools slide rotates
//! every 3.5s until a tool tab is picked.

use std::time::{Duration, Instant};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::FocusTrapElement as _;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Context, FontWeight, Global,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, ease_out_quint, pulsating_between,
};

use super::OverlayHost;
use crate::components::focusable_button;
use crate::state::ActiveOverlay;
use crate::theme::{Color, StreamglassPalette, metrics, motion, radii, space, typography};
use crate::windows::ui;

/// Breakpoints, Scripts, Map Local, Network conditions: (name, text, stage caption).
pub const TOOLS: [(&str, &str, &str); 4] = [
    (
        "Breakpoints",
        "Pause a request, response or SSE event, edit it, then let it go.",
        "GET /orders · paused",
    ),
    (
        "Scripts",
        "Rewrite matching traffic automatically with a few lines of JavaScript.",
        "x-env: staging · set",
    ),
    (
        "Map Local",
        "Answer a request from a file on this Mac instead of the server.",
        "GET /orders → orders.json",
    ),
    (
        "Network Conditioner",
        "Throttle bandwidth and add latency to see how your app copes.",
        "GET /orders · 2.4 s",
    ),
];
/// Interval between automatic tool highlights on the Tools onboarding slide.
pub const TOOL_ROTATE: Duration = Duration::from_millis(3500);
/// Total number of onboarding slides.
pub const STEP_COUNT: usize = 5;

const STREAM_EVENTS: [&str; 4] = [
    "delta \"Hel\"",
    "delta \"lo, \"",
    "delta \"wor\"",
    "delta \"ld\"",
];
const STREAM_EVENT_MS: u64 = 700;
const AGENT_QUESTION: &str = "why did checkout return 401?";
const AGENT_TYPE_MS: u64 = 45;
const AGENT_LINE_GAP_MS: u64 = 450;
/// Entrance of a staggered stage element (traffic rows, certificate chips, the check mark).
const STAGE_ITEM_MS: u64 = 440;
/// Extra duration per staggered item so later items land a beat after earlier ones.
const STAGE_STAGGER_MS: u64 = 100;
/// Corner radius of the illustrated mock cards on the tour stage.
const STAGE_CARD_RADIUS: f32 = 10.0;
/// Blink period of the fake terminal cursor on the agent slide.
const CURSOR_BLINK_MS: u64 = 1000;

/// What to do after marking the welcome tour finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TourFinishAction {
    /// Dismiss the onboarding overlay.
    Close,
    /// Transition directly into the interactive interface walkthrough.
    StartWalkthrough,
}

/// `(title, text, note)` of slide `step` (the Tools slide shows tool `tool`).
#[must_use]
pub fn slide(step: usize, tool: usize) -> (&'static str, &'static str, &'static str) {
    match step {
        0 => (
            "Welcome to Streamglass",
            "See every HTTP, HTTPS and SSE request your apps make, as it happens.",
            "Click a request to read its headers, body and timing. Streams show each event as it \
             arrives.",
        ),
        1 => (
            "Connect",
            "Pick a device and turn on capture.",
            "This Mac and simulators take one click. Phones scan a QR code, and you approve \
             each new device once.",
        ),
        2 => (
            "Trust the certificate",
            "HTTPS stays encrypted until you trust the Streamglass certificate and add the \
             domain to inspect.",
            "On iPhone, also turn on full trust in Settings → General → About → Certificate Trust \
             Settings.",
        ),
        3 => {
            let (name, text, _) = TOOLS[tool % TOOLS.len()];
            (
                name,
                text,
                "The inspector is read-only. Breakpoints and scripts open in their own windows.",
            )
        }
        _ => (
            "Let your AI drive",
            "A local MCP server lets your coding agent search and inspect captures.",
            "Turn it on in Settings → Agent (MCP). It listens on 127.0.0.1, needs a token, and \
             asks before it sends or changes traffic.",
        ),
    }
}

/// Clamped step (`go`), shared by the tour and the walkthrough.
#[must_use]
pub fn step_to(current: usize, delta: isize, count: usize) -> usize {
    (current as isize + delta).clamp(0, count.saturating_sub(1) as isize) as usize
}

/// Tool shown on the Tools slide: the picked one, else rotating since `since`.
#[must_use]
pub fn tool_index(picked: Option<usize>, since: Instant, now: Instant) -> usize {
    picked.unwrap_or_else(|| {
        (now.saturating_duration_since(since).as_millis() / TOOL_ROTATE.as_millis()) as usize
            % TOOLS.len()
    })
}

#[derive(Default)]
struct TourState {
    picked: Option<usize>,
    tool_since: Option<Instant>,
    step: Option<usize>,
    step_entered: Option<Instant>,
    tick_scheduled: bool,
    generation: u64,
}
impl Global for TourState {}

/// Reset tour state when opening the welcome tour fresh (not during its exit fade).
pub(super) fn reset_tour_state(cx: &mut App) {
    cx.set_global(TourState::default());
}

/// Mark the tour seen, persist, then execute `action`.
pub fn finish(action: TourFinishAction, cx: &mut App) {
    let store = crate::store(cx);
    store.update(cx, |s, cx| {
        s.prefs.onboarding_done = true;
        if let Some(Err(error)) = s.save_prefs() {
            tracing::warn!(%error, "saving preferences failed");
        }
        cx.notify();
    });
    let next = match action {
        TourFinishAction::Close => ActiveOverlay::None,
        TourFinishAction::StartWalkthrough => ActiveOverlay::Walkthrough,
    };
    super::show(next, cx);
}

fn stagger_progress(delta: f32, start: f32) -> f32 {
    if start >= 1.0 {
        return 1.0;
    }
    ((delta - start) / (1.0 - start)).clamp(0.0, 1.0)
}

fn stage(
    step: usize,
    tool: usize,
    elapsed: Duration,
    epoch: u64,
    slide_gen: u64,
    p: &StreamglassPalette,
    cx: &mut Context<OverlayHost>,
) -> AnyElement {
    let mono = ui::mono(cx);
    let elapsed_ms = elapsed.as_millis() as u64;
    let method = |text: &'static str, tone: Color| {
        div()
            .w(px(42.0))
            .flex_none()
            .font_weight(FontWeight::BOLD)
            .text_color(tone.to_hsla())
            .child(text)
    };
    let traffic_row = |idx: usize,
                       m: &'static str,
                       m_tone: Color,
                       host: &'static str,
                       status: &'static str,
                       s_tone: Color,
                       selected: bool,
                       last: bool|
     -> AnyElement {
        div()
            .h(px(23.0))
            .px(px(space::LG))
            .flex()
            .items_center()
            .gap(px(space::MD))
            .when(selected, |d| d.bg(p.raised.to_hsla()))
            .when(!last && !selected, |d| {
                d.border_b_1().border_color(p.line_subtle.to_hsla())
            })
            .child(method(m, m_tone))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_color(p.text.to_hsla())
                    .child(host),
            )
            .child(
                div()
                    .flex_none()
                    .font_weight(if selected {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(s_tone.to_hsla())
                    .child(status),
            )
            .relative()
            .with_animation(
                SharedString::from(format!("ob-s0-r{idx}-{epoch}-{slide_gen}")),
                Animation::new(Duration::from_millis(
                    STAGE_ITEM_MS + idx as u64 * STAGE_STAGGER_MS,
                ))
                .with_easing(ease_out_quint()),
                move |el, d| {
                    let t = stagger_progress(d, idx as f32 * 0.14);
                    el.opacity(t).left(px(-14.0 * (1.0 - t)))
                },
            )
            .into_any_element()
    };

    match step {
        0 => {
            let shown = ((elapsed_ms / STREAM_EVENT_MS) as usize).min(STREAM_EVENTS.len());
            let mut events_box = div()
                .h(px(66.0))
                .py(px(2.0))
                .flex()
                .flex_col()
                .border_b_1()
                .border_color(p.line.to_hsla());
            for (i, ev) in STREAM_EVENTS.iter().take(shown).enumerate() {
                events_box = events_box.child(
                    div()
                        .h(px(15.0))
                        .pl(px(52.0))
                        .pr(px(space::LG))
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .text_color(p.muted.to_hsla())
                        .child(SharedString::from(format!("event #{} · {ev}", i + 1)))
                        .relative()
                        .with_animation(
                            SharedString::from(format!("ob-s0-ev-{i}-{epoch}-{slide_gen}")),
                            Animation::new(Duration::from_millis(motion::CONTENT_SWAP_MS))
                                .with_easing(ease_out_quint()),
                            |el, d| el.opacity(d).top(px(motion::MENU_SLIDE_PX * (1.0 - d))),
                        ),
                );
            }
            div()
                .w(px(368.0))
                .rounded(px(STAGE_CARD_RADIUS))
                .border_1()
                .border_color(p.line.to_hsla())
                .bg(p.bg.to_hsla())
                .overflow_hidden()
                .font_family(mono)
                .text_size(px(11.0))
                .child(traffic_row(
                    0,
                    "GET",
                    p.q_get,
                    "api.example.com/user",
                    "200",
                    p.q_ok,
                    false,
                    false,
                ))
                .child(traffic_row(
                    1,
                    "POST",
                    p.q_post,
                    "chat.example.com/conversation",
                    "SSE",
                    p.accent,
                    true,
                    false,
                ))
                .child(events_box)
                .child(traffic_row(
                    2,
                    "GET",
                    p.q_get,
                    "images.example.com/hero.jpg",
                    "304",
                    p.muted,
                    false,
                    false,
                ))
                .child(traffic_row(
                    3,
                    "GET",
                    p.q_get,
                    "api.example.com/orders",
                    "401",
                    p.q_warn,
                    false,
                    true,
                ))
                .relative()
                .with_animation(
                    SharedString::from(format!("ob-s0-card-{epoch}-{slide_gen}")),
                    Animation::new(Duration::from_millis(motion::DETAILS_MS))
                        .with_easing(ease_out_quint()),
                    |el, d| el.opacity(d).top(px(motion::DIALOG_SLIDE_PX * (1.0 - d))),
                )
                .into_any_element()
        }
        1 => {
            let toggle = div().relative().w(px(34.0)).h(px(20.0)).flex_none().child(
                div()
                    .size_full()
                    .rounded_full()
                    .bg(p.accent.to_hsla())
                    .relative()
                    .child(
                        div()
                            .absolute()
                            .right(px(3.0))
                            .top(px(3.0))
                            .size(px(14.0))
                            .rounded_full()
                            .bg(p.q_on_accent.to_hsla()),
                    ),
            );
            let live_dot = crate::components::motion::pulse(
                div().size(px(7.0)).rounded_full().bg(p.q_ok.to_hsla()),
                "ob-live-dot",
                Animation::new(Duration::from_millis(motion::SSE_PULSE_MS))
                    .with_easing(pulsating_between(0.2, 1.0)),
                0.7,
                |el, d| el.opacity(d),
            );
            div()
                .w(px(310.0))
                .p(px(space::XL))
                .rounded(px(STAGE_CARD_RADIUS))
                .border_1()
                .border_color(p.line.to_hsla())
                .bg(p.bg.to_hsla())
                .flex()
                .flex_col()
                .child(ui::muted("Connect device", p))
                .child(
                    div()
                        .mt(px(space::MD))
                        .p(px(space::LG))
                        .rounded(px(radii::CALLOUT))
                        .bg(p.raised.to_hsla())
                        .flex()
                        .items_center()
                        .gap(px(space::LG))
                        .child(ui::icon(IconName::Laptop, 20.0, p.text))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child("This Mac"),
                                )
                                .child(
                                    div()
                                        .font_family(mono)
                                        .text_size(px(11.0))
                                        .text_color(p.muted.to_hsla())
                                        .child("This Mac · 127.0.0.1:9090"),
                                ),
                        )
                        .child(toggle),
                )
                .child(
                    div()
                        .mt(px(space::LG))
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .text_size(px(11.5))
                        .text_color(p.q_ok.to_hsla())
                        .child(live_dot)
                        .child("Capturing"),
                )
                .relative()
                .with_animation(
                    SharedString::from(format!("ob-s1-card-{epoch}-{slide_gen}")),
                    Animation::new(Duration::from_millis(motion::DETAILS_MS))
                        .with_easing(ease_out_quint()),
                    |el, d| el.opacity(d).top(px(motion::DIALOG_SLIDE_PX * (1.0 - d))),
                )
                .into_any_element()
        }
        2 => {
            let shield = div()
                .relative()
                .size(px(92.0))
                .flex()
                .items_center()
                .justify_center()
                .child(crate::components::motion::pulse(
                    div()
                        .size(px(78.0))
                        .rounded_full()
                        .bg(p.accent.mix(p.bg, 14.0).to_hsla()),
                    "ob-shield-glow",
                    Animation::new(Duration::from_millis(motion::SSE_PULSE_MS))
                        .with_easing(pulsating_between(0.45, 0.95)),
                    0.7,
                    |el, d| el.opacity(d),
                ))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(ui::icon(IconName::Shield, 70.0, p.accent)),
                )
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(ui::icon(IconName::Check, 28.0, p.q_ok))
                        .with_animation(
                            SharedString::from(format!("ob-cert-check-{epoch}-{slide_gen}")),
                            Animation::new(Duration::from_millis(STAGE_ITEM_MS))
                                .with_easing(ease_out_quint()),
                            |el, d| {
                                let t = stagger_progress(d, 0.25);
                                el.opacity(t).top(px(motion::DIALOG_SLIDE_PX * (1.0 - t)))
                            },
                        ),
                );
            let chip = |idx: usize, label: &'static str, placeholder: bool| {
                div()
                    .relative()
                    .px(px(space::LG))
                    .py(px(space::SM))
                    .rounded(px(radii::SELECTED_ROW))
                    .border_1()
                    .border_color(
                        if placeholder {
                            p.control_border
                        } else {
                            p.line
                        }
                        .to_hsla(),
                    )
                    .when(placeholder, |d| d.border_dashed())
                    .bg(if placeholder { p.bg } else { p.raised }.to_hsla())
                    .font_family(mono.clone())
                    .text_size(px(11.5))
                    .text_color(if placeholder { p.muted } else { p.text }.to_hsla())
                    .child(label)
                    .with_animation(
                        SharedString::from(format!("ob-cert-chip-{idx}-{epoch}-{slide_gen}")),
                        Animation::new(Duration::from_millis(
                            STAGE_ITEM_MS + idx as u64 * STAGE_STAGGER_MS,
                        ))
                        .with_easing(ease_out_quint()),
                        move |el, d| {
                            let t = stagger_progress(d, idx as f32 * 0.22);
                            el.opacity(t).left(px(10.0 * (1.0 - t)))
                        },
                    )
            };
            div()
                .flex()
                .items_center()
                .gap(px(space::XXXL))
                .child(shield)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(space::SM))
                        .items_start()
                        .child(ui::muted("TLS allowlist", p))
                        .child(chip(0, "api.example.com", false))
                        .child(chip(1, "chat.example.com", false))
                        .child(chip(2, "+ Add domain", true)),
                )
                .into_any_element()
        }
        3 => {
            let icons = [
                IconName::Pause,
                IconName::CodeXml,
                IconName::FileInput,
                IconName::Gauge,
            ];
            let tool_btn = |i: usize| -> AnyElement {
                let on = i == tool;
                let (name, ..) = TOOLS[i];
                div()
                    .id(SharedString::from(format!("ob-tool-{i}")))
                    .flex_1()
                    .h(px(36.0))
                    .px(px(space::LG))
                    .rounded(px(radii::SELECTED_ROW))
                    .border_1()
                    .border_color(if on { p.accent } else { p.line_strong }.to_hsla())
                    .bg(if on {
                        p.accent.mix(p.bg, 18.0)
                    } else {
                        p.raised
                    }
                    .to_hsla())
                    .text_color(if on { p.text } else { p.muted }.to_hsla())
                    .when(!on, |d| {
                        d.hover(|s| s.bg(p.hover.to_hsla()).text_color(p.text.to_hsla()))
                    })
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .text_size(px(typography::BASE))
                    .font_weight(if on {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .cursor_pointer()
                    .child(ui::icon(
                        icons[i],
                        14.0,
                        if on { p.accent } else { p.muted },
                    ))
                    .child(div().min_w(px(0.0)).truncate().child(name))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.default_global::<TourState>().picked = Some(i);
                        cx.notify();
                    }))
                    .into_any_element()
            };
            div()
                .w(px(360.0))
                .flex()
                .flex_col()
                .gap(px(space::MD))
                .child(
                    div()
                        .flex()
                        .gap(px(space::MD))
                        .child(tool_btn(0))
                        .child(tool_btn(1)),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(space::MD))
                        .child(tool_btn(2))
                        .child(tool_btn(3)),
                )
                .child(
                    div()
                        .w_full()
                        .px(px(space::LG))
                        .py(px(space::MD))
                        .rounded(px(radii::CALLOUT))
                        .border_1()
                        .border_color(p.line.to_hsla())
                        .bg(p.raised.to_hsla())
                        .font_family(mono)
                        .text_size(px(11.5))
                        .text_color(p.muted.to_hsla())
                        .child(TOOLS[tool].2)
                        .relative()
                        .with_animation(
                            SharedString::from(format!("ob-tool-cap-{tool}-{epoch}-{slide_gen}")),
                            Animation::new(Duration::from_millis(motion::CONTENT_SWAP_MS))
                                .with_easing(ease_out_quint()),
                            |el, d| el.opacity(d),
                        ),
                )
                .with_animation(
                    SharedString::from(format!("ob-s3-card-{epoch}-{slide_gen}")),
                    Animation::new(Duration::from_millis(motion::DETAILS_MS))
                        .with_easing(ease_out_quint()),
                    |el, d| el.opacity(d),
                )
                .into_any_element()
        }
        _ => {
            let total_chars = AGENT_QUESTION.chars().count();
            let typed = ((elapsed_ms / AGENT_TYPE_MS) as usize).min(total_chars);
            let typed_text: String = AGENT_QUESTION.chars().take(typed).collect();
            let done_typing_ms = total_chars as u64 * AGENT_TYPE_MS;
            let lines = if typed < total_chars {
                0usize
            } else {
                ((elapsed_ms.saturating_sub(done_typing_ms)) / AGENT_LINE_GAP_MS).min(3) as usize
            };
            let answer_line = |idx: usize, checked: bool, text: &'static str| -> AnyElement {
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .text_size(px(11.0))
                    .when(checked, |d| {
                        d.child(ui::icon(IconName::Check, 12.0, p.q_ok))
                            .text_color(p.muted.to_hsla())
                    })
                    .when(!checked, |d| {
                        d.font_weight(FontWeight::MEDIUM)
                            .text_color(p.text.to_hsla())
                    })
                    .child(text)
                    .relative()
                    .with_animation(
                        SharedString::from(format!("ob-s4-ans-{idx}-{epoch}-{slide_gen}")),
                        Animation::new(Duration::from_millis(motion::CONTENT_SWAP_MS))
                            .with_easing(ease_out_quint()),
                        |el, d| el.opacity(d).top(px(motion::MENU_SLIDE_PX * (1.0 - d))),
                    )
                    .into_any_element()
            };
            let cursor = crate::components::motion::pulse(
                div()
                    .w(px(6.0))
                    .h(px(13.0))
                    .rounded(px(1.0))
                    .bg(p.text.to_hsla()),
                "ob-cursor-blink",
                Animation::new(Duration::from_millis(CURSOR_BLINK_MS)).with_steps(2),
                1.0,
                |el, d| el.opacity(if d < 0.5 { 1.0 } else { 0.0 }),
            );
            div()
                .w(px(430.0))
                .min_h(px(140.0))
                .p(px(space::XL))
                .rounded(px(STAGE_CARD_RADIUS))
                .border_1()
                .border_color(p.line.to_hsla())
                .bg(p.input.to_hsla())
                .font_family(mono)
                .text_size(px(11.5))
                .flex()
                .flex_col()
                .gap(px(space::XS))
                .child(div().text_color(p.muted.to_hsla()).child("$ claude"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(p.accent.to_hsla())
                                .child(">"),
                        )
                        .child(div().text_color(p.text.to_hsla()).child(typed_text))
                        .child(cursor),
                )
                .child(
                    div()
                        .mt(px(space::SM))
                        .flex()
                        .flex_col()
                        .gap(px(space::XS))
                        .when(lines > 0, |d| {
                            d.child(answer_line(
                                0,
                                true,
                                "streamglass.search_captures  host:api.example.com",
                            ))
                        })
                        .when(lines > 1, |d| {
                            d.child(answer_line(1, true, "streamglass.get_capture  #412"))
                        })
                        .when(lines > 2, |d| {
                            d.child(answer_line(2, false, "Token expired before the call."))
                        }),
                )
                .relative()
                .with_animation(
                    SharedString::from(format!("ob-s4-card-{epoch}-{slide_gen}")),
                    Animation::new(Duration::from_millis(motion::DETAILS_MS))
                        .with_easing(ease_out_quint()),
                    |el, d| el.opacity(d).top(px(motion::DIALOG_SLIDE_PX * (1.0 - d))),
                )
                .into_any_element()
        }
    }
}

fn next_slide_tick(
    step: usize,
    picked: Option<usize>,
    tool_since: Instant,
    now: Instant,
    elapsed: Duration,
) -> Option<Duration> {
    let elapsed_ms = elapsed.as_millis() as u64;
    match step {
        0 => {
            let shown = (elapsed_ms / STREAM_EVENT_MS) as usize;
            (shown < STREAM_EVENTS.len()).then(|| {
                Duration::from_millis(
                    ((shown as u64 + 1) * STREAM_EVENT_MS)
                        .saturating_sub(elapsed_ms)
                        .max(16),
                )
            })
        }
        3 if picked.is_none() => {
            let rem = (now.saturating_duration_since(tool_since).as_millis()
                % TOOL_ROTATE.as_millis()) as u64;
            Some(
                TOOL_ROTATE
                    .saturating_sub(Duration::from_millis(rem))
                    .max(Duration::from_millis(16)),
            )
        }
        4 => {
            let total_chars = AGENT_QUESTION.chars().count() as u64;
            let typed = (elapsed_ms / AGENT_TYPE_MS).min(total_chars);
            if typed < total_chars {
                Some(Duration::from_millis(
                    ((typed + 1) * AGENT_TYPE_MS)
                        .saturating_sub(elapsed_ms)
                        .max(16),
                ))
            } else {
                let done_typing_ms = total_chars * AGENT_TYPE_MS;
                let lines =
                    ((elapsed_ms.saturating_sub(done_typing_ms)) / AGENT_LINE_GAP_MS).min(3);
                (lines < 3).then(|| {
                    Duration::from_millis(
                        (done_typing_ms + (lines + 1) * AGENT_LINE_GAP_MS)
                            .saturating_sub(elapsed_ms)
                            .max(16),
                    )
                })
            }
        }
        _ => None,
    }
}

impl OverlayHost {
    fn set_onboarding_step(&mut self, next: usize, cx: &mut Context<Self>) {
        if self.onboarding_step != next {
            self.onboarding_step = next;
            let state = cx.default_global::<TourState>();
            state.step = Some(next);
            state.step_entered = Some(Instant::now());
            state.tick_scheduled = false;
            state.generation = state.generation.wrapping_add(1);
            if next != 3 {
                state.tool_since = None;
            }
            cx.notify();
        }
    }

    fn go_onboarding(&mut self, delta: isize, cx: &mut Context<Self>) {
        let next = step_to(self.onboarding_step, delta, STEP_COUNT);
        self.set_onboarding_step(next, cx);
    }

    fn onboarding_primary(&mut self, cx: &mut Context<Self>) {
        if self.onboarding_step + 1 >= STEP_COUNT {
            finish(TourFinishAction::StartWalkthrough, cx);
        } else {
            self.go_onboarding(1, cx);
        }
    }

    pub(super) fn render_onboarding(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let reduce_motion = cx.reduce_motion();
        let step = self.onboarding_step.min(STEP_COUNT - 1);
        let now = Instant::now();
        let tools_hovered = self.onboarding_tools_hovered;
        let (picked, tool_since, elapsed, slide_gen, wait_to_spawn) = {
            let state = cx.default_global::<TourState>();
            if state.step != Some(step) {
                state.step = Some(step);
                state.step_entered = Some(now);
                state.tick_scheduled = false;
                state.generation = state.generation.wrapping_add(1);
                if step != 3 {
                    state.tool_since = None;
                }
            }
            let entered = *state.step_entered.get_or_insert(now);
            let tool_since = if step == 3 {
                *state.tool_since.get_or_insert(now)
            } else {
                now
            };
            let elapsed = if reduce_motion {
                Duration::from_secs(60)
            } else {
                now.saturating_duration_since(entered)
            };
            let next_tick = if reduce_motion || (step == 3 && tools_hovered) {
                None
            } else {
                next_slide_tick(step, state.picked, tool_since, now, elapsed)
            };
            let wait_to_spawn = if let Some(wait) = next_tick.filter(|_| !state.tick_scheduled) {
                state.tick_scheduled = true;
                Some(wait)
            } else {
                None
            };
            (
                state.picked,
                tool_since,
                elapsed,
                state.generation,
                wait_to_spawn,
            )
        };
        if let Some(wait) = wait_to_spawn {
            let spawn_gen = slide_gen;
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |_, cx| {
                    let s = cx.default_global::<TourState>();
                    if s.generation == spawn_gen {
                        s.tick_scheduled = false;
                    }
                    if crate::store(cx).read(cx).overlay == ActiveOverlay::Onboarding {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let tool = tool_index(picked, tool_since, now);
        let (title, text, note) = slide(step, tool);
        let last = step + 1 == STEP_COUNT;
        let epoch = self.overlay_epoch;
        let top = div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(space::XXL))
            .py(px(space::MD))
            .child(ui::muted(format!("{} / {STEP_COUNT}", step + 1), &p))
            .child(
                div().when(last, |d| d.invisible()).child(
                    Button::new("ob-skip")
                        .small()
                        .ghost()
                        .h(px(metrics::CONTROL_SM))
                        .label("End tour")
                        .when(!last, |b| {
                            b.cursor_pointer()
                                .on_click(|_, _, cx| finish(TourFinishAction::Close, cx))
                        }),
                ),
            );
        let dots = div()
            .flex()
            .items_center()
            .gap(px(0.0))
            .children((0..STEP_COUNT).map(|i| {
                let active = i == step;
                let group_name = SharedString::from(format!("ob-dot-group-{i}"));
                let dot_btn = div()
                    .id(SharedString::from(format!("ob-dot-{i}")))
                    .group(group_name.clone())
                    .h(px(metrics::CONTROL_SM))
                    .w(px(if active { 32.0 } else { 24.0 }))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radii::BUTTON))
                    .cursor_pointer()
                    .child(
                        div()
                            .h(px(6.0))
                            .w(px(if active { 20.0 } else { 6.0 }))
                            .rounded_full()
                            .bg(if active { p.accent } else { p.muted }.to_hsla())
                            .when(!active, |d| {
                                d.group_hover(group_name, |s| s.bg(p.text.to_hsla()))
                            }),
                    );
                focusable_button(dot_btn, &p)
                    .aria_label(format!("Step {} of {STEP_COUNT}", i + 1))
                    .on_click(cx.listener(move |this, _, _, cx| this.set_onboarding_step(i, cx)))
            }));
        let actions = div()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .when(step > 0, |d| {
                d.child(
                    Button::new("ob-back")
                        .px(px(14.0))
                        .label("Back")
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.go_onboarding(-1, cx))),
                )
            })
            .when(last, |d| {
                d.child(
                    Button::new("ob-start")
                        .px(px(14.0))
                        .label("Done")
                        .cursor_pointer()
                        .on_click(|_, _, cx| finish(TourFinishAction::Close, cx)),
                )
            })
            .child(
                Button::new("ob-next")
                    .primary()
                    .px(px(14.0))
                    .label(if last { "Show me around" } else { "Next" })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.onboarding_primary(cx))),
            );
        let body = div()
            .id("ob-body-wrap")
            .h(px(136.0))
            .flex_none()
            .px(px(space::XXL))
            .pt(px(space::XL))
            .pb(px(space::LG))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.onboarding_tools_hovered != *hovered {
                    this.onboarding_tools_hovered = *hovered;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .child(
                        div()
                            .text_size(px(typography::ONBOARDING_H2))
                            .font_weight(FontWeight::MEDIUM)
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .line_height(px(21.0))
                            .text_color(p.muted.to_hsla())
                            .child(text),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(p.muted.to_hsla())
                            .child(note),
                    )
                    .with_animation(
                        SharedString::from(format!("ob-body-{step}-{epoch}")),
                        Animation::new(Duration::from_millis(motion::CONTENT_SWAP_MS))
                            .with_easing(ease_out_quint()),
                        |el, d| el.opacity(d).top(px(motion::DIALOG_SLIDE_PX * (1.0 - d))),
                    ),
            );
        // `dialog.onboarding`: `--bg` frame with a `--line` border; the stage below is `--panel`.
        let dialog = Self::dialog(metrics::ONBOARDING_WIDTH, window, cx)
            .bg(p.bg.to_hsla())
            .border_color(p.line.to_hsla())
            .child(top)
            .child(
                div()
                    .id("ob-stage-wrap")
                    .h(px(metrics::ONBOARDING_STAGE_HEIGHT))
                    .flex_none()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(p.panel.to_hsla())
                    .border_y_1()
                    .border_color(p.line.to_hsla())
                    .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                        if this.onboarding_tools_hovered != *hovered {
                            this.onboarding_tools_hovered = *hovered;
                            cx.notify();
                        }
                    }))
                    .child(stage(step, tool, elapsed, epoch, slide_gen, &p, cx)),
            )
            .child(body)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(space::XXL))
                    .py(px(space::XL))
                    .child(dots)
                    .child(actions),
            );
        div()
            .absolute()
            .inset_0()
            .key_context(crate::actions::contexts::TOUR)
            .track_focus(&self.focus)
            .tab_stop(false)
            .tab_group()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "right" => this.go_onboarding(1, cx),
                    "left" => this.go_onboarding(-1, cx),
                    "enter" => this.onboarding_primary(cx),
                    "escape" => finish(TourFinishAction::Close, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .child(self.present_dialog(
                dialog,
                None,
                |_, _, cx| finish(TourFinishAction::Close, cx),
                cx,
            ))
            .focus_trap(
                SharedString::from(format!("onboarding-trap-{}", self.overlay_epoch)),
                &self.focus,
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_clamp_at_both_ends() {
        assert_eq!(step_to(0, -1, STEP_COUNT), 0);
        assert_eq!(step_to(0, 1, STEP_COUNT), 1);
        assert_eq!(step_to(4, 1, STEP_COUNT), 4);
        assert_eq!(step_to(3, 1, STEP_COUNT), 4);
        assert_eq!(step_to(0, 1, 0), 0);
    }

    #[test]
    fn slides_follow_reference_copy() {
        assert_eq!(slide(0, 0).0, "Welcome to Streamglass");
        assert_eq!(slide(3, 2).0, "Map Local");
        assert!(
            slide(4, 0).2.contains("Settings → Agent (MCP)"),
            "working-tree note"
        );
    }

    #[test]
    fn tools_rotate_until_picked() {
        let t0 = Instant::now();
        assert_eq!(tool_index(None, t0, t0), 0);
        assert_eq!(tool_index(None, t0, t0 + TOOL_ROTATE), 1);
        assert_eq!(tool_index(None, t0, t0 + TOOL_ROTATE * 5), 1, "wraps");
        assert_eq!(tool_index(Some(3), t0, t0 + TOOL_ROTATE), 3);
    }
}
