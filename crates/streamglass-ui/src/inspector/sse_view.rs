//! Events tab (port of `SseTimeline.tsx`, `SseEventList.tsx` and `sse-status.tsx`).
//!
//! The timeline summarises the stream (status pill with a live pulse, Connecting → Open →
//! Streaming → end strip with offsets, tiles, gap statistics and the latest 100 deliveries).
//! The list shows the newest [`PAGE`] events with "Earlier (N)" pagination; each row is a
//! short preview and only expanded rows own a read-only [`CodeViewer`].

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, AppContext as _, Context, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, pulsating_between,
};
use streamglass_core::{CaptureRecord, SseEvent, SseStatus, StateRow};

use super::waterfall::{self, GapInput, format_ms};
use super::{CodeViewer, InspectorPanel, ui};
use crate::state::{InspectorTab, format_request_time, started_at_ms};
use crate::theme::{ActiveStreamglassTheme, Color, StreamglassPalette, typography};

/// Events per page of the list (newest first page, "Earlier" adds another).
pub const PAGE: usize = 500;
/// Characters of a collapsed event preview.
pub const PREVIEW: usize = 600;
/// Deliveries listed in the timeline strip.
pub const LATEST: usize = 100;

/// `SseTone`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Pending,
    Live,
    Done,
    Warn,
    Bad,
}

impl Tone {
    /// Returns the palette color representing this status tone.
    #[must_use]
    pub fn color(self, palette: &StreamglassPalette) -> Color {
        match self {
            Self::Pending => palette.muted,
            Self::Live => palette.signal_online,
            Self::Done => palette.text_secondary,
            Self::Warn => palette.q_warn,
            Self::Bad => palette.danger,
        }
    }
}

/// `SSE_STATUS[status]`: label, tone and description.
#[must_use]
pub fn status_info(status: SseStatus) -> (&'static str, Tone, &'static str) {
    match status {
        SseStatus::Connecting => (
            "Connecting",
            Tone::Pending,
            "Request sent; waiting for response headers.",
        ),
        SseStatus::Open => (
            "Open",
            Tone::Live,
            "Response headers received; waiting for the first event.",
        ),
        SseStatus::Streaming => ("Streaming", Tone::Live, "Events are arriving."),
        SseStatus::ServerClosed => (
            "Finished by server",
            Tone::Done,
            "The server ended the stream cleanly.",
        ),
        SseStatus::ClientClosed => (
            "Disconnected by client",
            Tone::Warn,
            "The client closed or cancelled the stream.",
        ),
        SseStatus::ServerDropped => (
            "Dropped by server",
            Tone::Bad,
            "The server closed the connection before the response completed.",
        ),
        SseStatus::StreamReset => ("Stream reset", Tone::Warn, "The HTTP/2 stream was reset."),
        SseStatus::ProxyClosed => (
            "Closed by Streamglass",
            Tone::Warn,
            "A rule, scenario or proxy error ended the stream.",
        ),
        SseStatus::Error => (
            "Transport error",
            Tone::Bad,
            "The stream ended with an error.",
        ),
    }
}

/// `sseStatus(record)`: the row's engine status when present, else derived from the record.
#[must_use]
pub fn status(row: Option<&StateRow>, record: &CaptureRecord) -> SseStatus {
    row.and_then(|r| r.sse_status)
        .unwrap_or_else(|| SseStatus::from_record(record))
}

/// Whether the record is a stream that has not ended (drives the 1 s "Idle" ticker).
#[must_use]
pub fn is_live(row: Option<&StateRow>, record: &CaptureRecord) -> bool {
    let sse = record.is_sse_record() || row.is_some_and(|r| r.is_sse);
    sse && !status(row, record).is_ended()
}

/// Delivery state of one event.
#[must_use]
pub fn delivery(event: &SseEvent) -> &'static str {
    match event.forwarded {
        Some(false) => "Suppressed",
        Some(true) => "Forwarded",
        None => "Unknown",
    }
}

fn sequence_number_with_flags(
    event: &SseEvent,
    absolute: usize,
    all_zero: bool,
    zero_indexed: bool,
) -> u64 {
    if all_zero {
        return (absolute + 1) as u64;
    }
    let seq = event.sequence;
    if zero_indexed {
        seq + 1
    } else if seq > 0 {
        seq
    } else {
        (absolute + 1) as u64
    }
}

/// 1-based display sequence for row `absolute` in `events`.
///
/// - When all `sequence` fields are `0` (omitted in JSON), falls back to `absolute + 1`.
/// - When `sequence` is 0-indexed (`0, 1, 2, …`), shifts by `+1` so row 0 and row 1 never both show `1`.
/// - When `sequence` is already 1-indexed (`1, 2, …` or `101, 102, …`), uses `event.sequence`.
#[must_use]
pub fn event_sequence_number(events: &[SseEvent], absolute: usize) -> u64 {
    let Some(event) = events.get(absolute) else {
        return absolute.saturating_add(1) as u64;
    };
    let all_zero = events.iter().all(|e| e.sequence == 0);
    let zero_indexed = !all_zero && events.first().is_some_and(|e| e.sequence == 0);
    sequence_number_with_flags(event, absolute, all_zero, zero_indexed)
}

/// `toLocaleString()` for counts (`12,345`).
#[must_use]
pub fn group_thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Collapsed preview text, cut at [`PREVIEW`] characters.
#[must_use]
pub fn preview(event: &SseEvent) -> String {
    let text = event.data.as_deref().unwrap_or_default();
    match text.char_indices().nth(PREVIEW) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

fn gap_inputs(events: &[SseEvent]) -> Vec<GapInput> {
    events
        .iter()
        .map(|e| GapInput {
            received_at: e.received_at,
            gap_ms: e.gap_ms,
        })
        .collect()
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// Status dot; live tones pulse.
fn status_dot(tone: Tone, palette: &StreamglassPalette) -> AnyElement {
    let dot = div()
        .size(px(7.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(tone.color(palette).to_hsla());
    if matches!(tone, Tone::Live | Tone::Pending) {
        dot.with_animation(
            "sse-live-pulse",
            Animation::new(Duration::from_millis(1600))
                .repeat()
                .with_easing(pulsating_between(0.35, 1.0)),
            |dot, delta| dot.opacity(delta),
        )
        .into_any_element()
    } else {
        dot.into_any_element()
    }
}

impl InspectorPanel {
    pub(crate) fn render_events(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut children: Vec<AnyElement> = Vec::new();
        if record.events.is_empty() {
            children.push(
                ui::empty_state(
                    IconName::Radio,
                    None,
                    "No SSE events in this request.",
                    &palette,
                )
                .into_any_element(),
            );
        } else {
            children.push(self.render_event_list(record, cx));
        }
        children.push(self.render_sse_timeline(record, cx));
        children.extend(self.render_custom_fields(InspectorTab::Events, cx));
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .children(children)
            .into_any_element()
    }

    fn render_sse_timeline(&self, record: &CaptureRecord, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let key = "sse-timeline";
        let open = self.is_open(key, true);
        let header = ui::disclosure_header(
            "disclosure-sse-timeline",
            "SSE timeline",
            open,
            &palette,
            cx.listener(move |this, _, _, cx| this.toggle(key.into(), true, cx)),
        );
        if !open {
            return header;
        }
        let status = status(self.row(self.store.read(cx)), record);
        let (label, tone, description) = status_info(status);
        let live = matches!(tone, Tone::Pending | Tone::Live);
        let content_width = self.panel_width.map(|w| w - 24.0);
        let narrow = content_width.is_some_and(|w| w <= 420.0);
        let default = Default::default();
        let d = record.sse_diagnostics.as_ref().unwrap_or(&default);
        let start = started_at_ms(record.started_at);
        let at = |value: Option<f64>| value.and_then(started_at_ms);
        let elapsed = |time: Option<f64>| match (time, start) {
            (Some(t), Some(s)) => format!("{:.0} ms", (t - s).max(0.0)),
            _ => "—".into(),
        };
        let detail = d.end_detail.clone().filter(|s| !s.is_empty()).or_else(|| {
            d.end_reason
                .clone()
                .filter(|r| SseStatus::from_end_code(r).is_none() && !r.is_empty())
        });
        let events = &record.events;
        let count = if d.event_count > 0 {
            d.event_count
        } else if record.event_count > 0 {
            record.event_count
        } else {
            events.len() as u64
        };
        let ended = at(d.ended_at.or(record.ended_at));

        // Head: pill + end detail.
        let pill_border = if matches!(tone, Tone::Live | Tone::Warn | Tone::Bad) {
            tone.color(&palette).mix(palette.line, 35.0)
        } else {
            palette.line
        };
        let pill = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .py(px(3.0))
            .px(px(9.0))
            .rounded_full()
            .bg(palette.raised.to_hsla())
            .border_1()
            .border_color(pill_border.to_hsla())
            .text_size(px(11.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(tone.color(&palette).to_hsla())
            .child(status_dot(tone, &palette))
            .child(ui::selectable_text("sse-pill-label", label));
        let head = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(8.0))
            .child(pill)
            .children(detail.map(|t| {
                ui::selectable_muted("sse-detail", t, &palette)
                    .text_size(px(11.0))
                    .max_w_full()
            }));

        // Status strip: Connecting → Open → Streaming → end.
        let steps = [
            ("Connecting", start),
            ("Open", at(d.headers_at)),
            ("Streaming", at(d.first_event_at)),
            (if live { "Ended" } else { label }, ended),
        ];
        let current = if live {
            match status {
                SseStatus::Connecting => 0,
                SseStatus::Open => 1,
                _ => 2,
            }
        } else {
            3
        };
        let offset = |time: Option<f64>| match (time, start) {
            (Some(t), Some(s)) => format!("+{}", format_ms((t - s).max(0.0))),
            _ => String::new(),
        };
        let dot_color = if tone == Tone::Done {
            palette.text
        } else {
            tone.color(&palette)
        };
        let step_items: Vec<AnyElement> = steps
            .iter()
            .enumerate()
            .map(|(index, (step, time))| {
                let is_current = index == current;
                let skipped = index < current && time.is_none();
                let is_done = index < current && !skipped;
                let line_color = if is_done { palette.muted } else { palette.line };
                let (dot_bg, dot_border) = if is_done {
                    (palette.muted, palette.muted)
                } else if is_current {
                    (dot_color, dot_color)
                } else {
                    (palette.panel, palette.line_strong)
                };
                let label_color = if is_current {
                    palette.text
                } else if is_done {
                    palette.text_secondary
                } else if skipped {
                    palette.muted.opacity(0.6)
                } else {
                    palette.muted
                };
                let note = if skipped {
                    "not reached".to_string()
                } else if index <= current {
                    offset(*time)
                } else {
                    String::new()
                };
                if narrow {
                    div()
                        .relative()
                        .flex()
                        .items_baseline()
                        .gap(px(8.0))
                        .pl(px(20.0))
                        .when(index < 3, |d| d.pb(px(10.0)))
                        .when(index == 3, |d| d.pb_0())
                        .when(index < 3, |d| {
                            d.child(
                                div()
                                    .absolute()
                                    .left(px(4.0))
                                    .top(px(10.0))
                                    .bottom(px(-2.0))
                                    .w(px(2.0))
                                    .bg(line_color.to_hsla()),
                            )
                        })
                        .child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(2.0))
                                .size(px(10.0))
                                .rounded_full()
                                .border_2()
                                .bg(dot_bg.to_hsla())
                                .border_color(dot_border.to_hsla()),
                        )
                        .child(
                            ui::selectable_text(
                                format!("sse-step-lbl-{index}"),
                                SharedString::from(step.to_string()),
                            )
                            .flex_1()
                            .text_size(px(11.0))
                            .text_color(label_color.to_hsla())
                            .when(is_current, |d| d.font_weight(FontWeight::SEMIBOLD)),
                        )
                        .when(!note.is_empty(), |d| {
                            d.child(
                                ui::selectable_mono(format!("sse-step-off-{index}"), note, cx)
                                    .flex_shrink_0()
                                    .text_size(px(10.0))
                                    .text_color(palette.muted.to_hsla()),
                            )
                        })
                        .into_any_element()
                } else {
                    let track = div()
                        .h(px(10.0))
                        .relative()
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .absolute()
                                .top(px(4.0))
                                .left_0()
                                .h(px(2.0))
                                .bg(line_color.to_hsla())
                                .when(index < 3, |d| d.right_0())
                                .when(index == 3, |d| d.w(px(9.0))),
                        )
                        .child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size(px(10.0))
                                .rounded_full()
                                .border_2()
                                .bg(dot_bg.to_hsla())
                                .border_color(dot_border.to_hsla()),
                        );
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(track)
                        .child(
                            ui::selectable_text(
                                format!("sse-step-lbl-{index}"),
                                SharedString::from(step.to_string()),
                            )
                            .pt(px(6.0))
                            .pr(px(8.0))
                            .text_size(px(11.0))
                            .text_color(label_color.to_hsla())
                            .when(is_current, |d| d.font_weight(FontWeight::SEMIBOLD)),
                        )
                        .child(
                            div()
                                .mt(px(2.0))
                                .min_h(px(13.0))
                                .when(!note.is_empty(), |d| {
                                    d.child(
                                        ui::selectable_mono(
                                            format!("sse-step-off-{index}"),
                                            note,
                                            cx,
                                        )
                                        .text_size(px(10.0))
                                        .text_color(palette.muted.to_hsla()),
                                    )
                                }),
                        )
                        .into_any_element()
                }
            })
            .collect();
        let strip = div()
            .id("sse-status-strip")
            .flex()
            .when(narrow, |d| d.flex_col())
            .tooltip(move |window, cx| Tooltip::new(description).build(window, cx))
            .children(step_items);
        let last = at(d.last_event_at).or(at(d.headers_at));
        let idle = (live && status != SseStatus::Connecting)
            .then_some(last)
            .flatten()
            .map(|last| {
                ui::selectable_muted(
                    "sse-idle",
                    format!("Idle {}", format_ms((now_ms() - last).max(0.0))),
                    &palette,
                )
                .text_size(px(11.0))
            });

        // Tiles.
        let tile_items = [
            ("Headers", elapsed(at(d.headers_at))),
            ("First event", elapsed(at(d.first_event_at))),
            ("Events", count.to_string()),
            (
                "Bytes",
                d.event_bytes
                    .map_or_else(|| "—".to_string(), group_thousands),
            ),
            ("Total", if live { "—".into() } else { elapsed(ended) }),
        ];
        let cols = if narrow {
            2
        } else if content_width.is_some_and(|w| w >= 520.0) {
            5
        } else {
            3
        };
        let indexed_tiles: Vec<(usize, (&str, String))> =
            tile_items.into_iter().enumerate().collect();
        let tile_rows: Vec<AnyElement> = indexed_tiles
            .chunks(cols)
            .map(|chunk| {
                let pad = cols - chunk.len();
                div()
                    .flex()
                    .gap(px(8.0))
                    .children(chunk.iter().map(|(i, (label, value))| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .bg(palette.raised.to_hsla())
                            .rounded(px(7.0))
                            .px(px(10.0))
                            .py(px(8.0))
                            .child(
                                ui::selectable_muted(format!("sse-tile-lbl-{i}"), *label, &palette)
                                    .text_size(px(10.0)),
                            )
                            .child(
                                ui::selectable_mono(format!("sse-tile-val-{i}"), value.clone(), cx)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD),
                            )
                    }))
                    .children((0..pad).map(|_| div().flex_1().min_w_0()))
                    .into_any_element()
            })
            .collect();
        let tiles = div().flex().flex_col().gap(px(8.0)).children(tile_rows);

        // Gap statistics: engine totals, else the retained events.
        let stats = d
            .gap_stats
            .as_ref()
            .filter(|s| s.count > 0)
            .map(|s| (s.min_ms, s.avg_ms, s.p95_ms, s.max_ms))
            .or_else(|| {
                let retained: Vec<f64> = events.iter().filter_map(|e| e.gap_ms).collect();
                waterfall::gap_summary(&retained).map(|s| (s.min_ms, s.avg_ms, s.p95_ms, s.max_ms))
            });
        let gaps = stats.map(|(min, avg, p95, max)| {
            div()
                .flex()
                .flex_wrap()
                .items_baseline()
                .gap_x(px(14.0))
                .gap_y(px(4.0))
                .text_size(px(11.0))
                .child(
                    ui::selectable_muted("sse-gap-title", "Gap between events", &palette)
                        .mr(px(2.0)),
                )
                .children(
                    [
                        ("min", "sse-gap-min", min),
                        ("avg", "sse-gap-avg", avg),
                        ("p95", "sse-gap-p95", p95),
                        ("max", "sse-gap-max", max),
                    ]
                    .into_iter()
                    .map(|(label, id, value)| {
                        div()
                            .flex()
                            .items_baseline()
                            .gap(px(5.0))
                            .child(ui::muted(label, &palette).text_size(px(10.0)))
                            .child(
                                ui::selectable_mono(id, format_ms(value), cx).text_size(px(11.0)),
                            )
                    }),
                )
        });

        // Latest deliveries.
        let first = events.len().saturating_sub(LATEST);
        let deliveries: AnyElement = if events.is_empty() {
            ui::selectable_muted(
                "sse-empty-deliveries",
                if live {
                    "No events yet."
                } else {
                    "The stream ended without sending an event."
                },
                &palette,
            )
            .text_size(px(11.0))
            .into_any_element()
        } else {
            let header_row = div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .pb(px(3.0))
                .border_b_1()
                .border_color(palette.line.to_hsla())
                .text_size(px(typography::COLUMN_HEADING))
                .text_color(palette.text_secondary.to_hsla())
                .child(div().w(px(34.0)).flex_none().child("#"))
                .child(div().flex_1().min_w_0().child("Type"))
                .when(!narrow, |d| {
                    d.child(div().w(px(76.0)).flex_none().child("Received"))
                })
                .child(div().w(px(64.0)).flex_none().child("Gap"))
                .child(
                    div()
                        .w(px(if narrow { 28.0 } else { 86.0 }))
                        .flex_none()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child("Delivery"),
                );
            let all_zero = events.iter().all(|e| e.sequence == 0);
            let zero_indexed = !all_zero && events.first().is_some_and(|e| e.sequence == 0);
            let headers_at = at(d.headers_at);
            let rows: Vec<AnyElement> = events[first..]
                .iter()
                .enumerate()
                .map(|(offset, event)| {
                    let absolute = first + offset;
                    let received = event.received_at.and_then(started_at_ms);
                    let previous = absolute
                        .checked_sub(1)
                        .and_then(|i| events.get(i))
                        .and_then(|e| e.received_at)
                        .and_then(started_at_ms)
                        .or(if absolute == 0 { headers_at } else { None });
                    let gap = match (event.gap_ms, received, previous) {
                        (Some(g), _, _) => format_ms(g),
                        (None, Some(r), Some(p)) => format_ms((r - p).max(0.0)),
                        _ => "—".into(),
                    };
                    let state = delivery(event);
                    let color = match state {
                        "Forwarded" => palette.q_ok,
                        "Suppressed" => palette.q_warn,
                        _ => palette.muted,
                    };
                    let sequence =
                        sequence_number_with_flags(event, absolute, all_zero, zero_indexed)
                            .to_string();
                    let delivery_cell = if narrow {
                        div()
                            .id(SharedString::from(format!("sse-del-state-{absolute}")))
                            .w(px(28.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .tooltip(move |window, cx| Tooltip::new(state).build(window, cx))
                            .child(div().size(px(6.0)).rounded_full().bg(color.to_hsla()))
                            .into_any_element()
                    } else {
                        div()
                            .w(px(86.0))
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .size(px(6.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(color.to_hsla()),
                            )
                            .child(ui::selectable_text(
                                format!("sse-del-state-{absolute}"),
                                state,
                            ))
                            .into_any_element()
                    };
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .py(px(2.0))
                        .border_b_1()
                        .border_color(palette.line_subtle.to_hsla())
                        .child(
                            ui::selectable_mono(format!("sse-del-seq-{absolute}"), sequence, cx)
                                .w(px(34.0))
                                .flex_none(),
                        )
                        .child(
                            ui::selectable_text(
                                format!("sse-del-type-{absolute}"),
                                SharedString::from(
                                    event.event.clone().unwrap_or_else(|| "message".into()),
                                ),
                            )
                            .flex_1(),
                        )
                        .when(!narrow, |d| {
                            d.child(
                                ui::selectable_mono(
                                    format!("sse-del-recv-{absolute}"),
                                    event
                                        .received_at
                                        .map_or_else(|| "—".to_string(), format_request_time),
                                    cx,
                                )
                                .w(px(76.0))
                                .flex_none(),
                            )
                        })
                        .child(
                            ui::selectable_mono(format!("sse-del-gap-{absolute}"), gap, cx)
                                .w(px(64.0))
                                .flex_none(),
                        )
                        .child(delivery_cell)
                        .into_any_element()
                })
                .collect();
            div()
                .id("sse-deliveries")
                .max_h(px(240.0))
                .overflow_y_scroll()
                .restrict_scroll_to_axis()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(header_row)
                .children(rows)
                .into_any_element()
        };

        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(head)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(strip)
                            .children(idle),
                    )
                    .child(tiles)
                    .children(gaps)
                    .children(
                        record
                            .capture_warning
                            .clone()
                            .map(|w| ui::selectable_muted("sse-capture-warning", w, &palette)),
                    )
                    .child(deliveries)
                    .when(events.len() > LATEST, |d| {
                        d.child(
                            ui::selectable_muted("sse-latest-note", "Latest 100 shown", &palette)
                                .text_size(px(10.0)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn toggle_event(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.sse_list.expanded.remove(&index).is_none() {
            let data = self
                .record
                .as_ref()
                .and_then(|r| r.events.get(index))
                .and_then(|e| e.data.clone());
            let viewer = cx.new(|cx| CodeViewer::new(window, cx));
            viewer.update(cx, |v, cx| {
                v.show_body(data.as_deref(), false, None, window, cx)
            });
            self.sse_list.expanded.insert(index, viewer);
        }
        cx.notify();
    }

    fn render_event_list(&mut self, record: &CaptureRecord, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let events = &record.events;
        let headers_at = record
            .sse_diagnostics
            .as_ref()
            .and_then(|d| d.headers_at)
            .and_then(started_at_ms);
        let gaps = waterfall::event_gaps(&gap_inputs(events), headers_at);
        let finite: Vec<f64> = gaps
            .iter()
            .flatten()
            .copied()
            .filter(|g| g.is_finite())
            .collect();
        let limit = waterfall::long_gap_threshold(&finite);
        let first = events.len().saturating_sub(self.sse_list.shown);
        // Drop editors for rows that are no longer listed.
        self.sse_list
            .expanded
            .retain(|index, _| *index >= first && *index < events.len());

        let earlier = (first > 0).then(|| {
            Button::new("events-earlier")
                .label(format!("Earlier ({first})"))
                .ghost()
                .small()
                .cursor_pointer()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sse_list.shown += PAGE;
                    cx.notify();
                }))
        });
        let rows: Vec<AnyElement> = events[first..]
            .iter()
            .enumerate()
            .map(|(offset, event)| {
                let index = first + offset;
                let expanded = self.sse_list.expanded.get(&index).cloned();
                let open = expanded.is_some();
                let gap = gaps.get(index).copied().flatten().filter(|g| g.is_finite());
                let toggle =
                    cx.listener(move |this, _, window, cx| this.toggle_event(index, window, cx));
                let expand_from_preview =
                    cx.listener(move |this, _, window, cx| this.toggle_event(index, window, cx));
                let gap_badge = gap.map(|g| {
                    let long = g > limit;
                    div()
                        .flex_shrink_0()
                        .px(px(5.0))
                        .rounded(px(4.0))
                        .text_size(px(10.0))
                        .text_color(if long {
                            palette.event_gap_long.to_hsla()
                        } else {
                            palette.muted.to_hsla()
                        })
                        .when(long, |d| d.font_weight(FontWeight::SEMIBOLD))
                        .child(if long {
                            format!("▲ +{}", format_ms(g))
                        } else {
                            format!("+{}", format_ms(g))
                        })
                });
                let header = div()
                    .id(SharedString::from(format!("event-row-{index}")))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_click(toggle)
                    .child(
                        ui::icon(
                            if open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            },
                            12.0,
                            palette.muted,
                        )
                        .flex_shrink_0(),
                    )
                    .child(
                        ui::mono(format!("{:03}", index + 1), cx)
                            .flex_shrink_0()
                            .text_color(palette.muted.to_hsla()),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(
                                event.event.clone().unwrap_or_else(|| "message".into()),
                            )),
                    )
                    .children(gap_badge)
                    .child(div().flex_1())
                    .child(
                        ui::muted(
                            event
                                .received_at
                                .map(format_request_time)
                                .unwrap_or_default(),
                            &palette,
                        )
                        .flex_shrink_0()
                        .text_size(px(10.0)),
                    );
                let body: AnyElement = match expanded {
                    Some(viewer) => viewer.into_any_element(),
                    None => {
                        // The collapsed preview is a summary: clicking it expands the event,
                        // whose viewer supports selection, so the preview is plain text.
                        let preview_text = preview(event);
                        div()
                            .id(SharedString::from(format!("event-prev-{index}")))
                            .rounded(px(4.0))
                            .bg(palette.input.to_hsla())
                            .px(px(9.0))
                            .py(px(6.0))
                            .cursor_pointer()
                            .hover(|d| d.bg(palette.hover.to_hsla()))
                            .tooltip(|window, cx| Tooltip::new("Expand event").build(window, cx))
                            .on_click(expand_from_preview)
                            .when(!preview_text.is_empty(), |d| {
                                d.child(
                                    ui::mono(preview_text, cx)
                                        .max_h(px(58.0))
                                        .overflow_hidden()
                                        .text_color(palette.text_secondary.to_hsla()),
                                )
                            })
                            .into_any_element()
                    }
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .child(header)
                    .child(div().pl(px(18.0)).child(body))
                    .into_any_element()
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .children(earlier.map(|b| div().pb(px(4.0)).child(b)))
            .children(rows)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(1234), "1,234");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
        assert_eq!(status_info(SseStatus::ServerClosed).0, "Finished by server");
        let record = CaptureRecord {
            is_sse: Some(true),
            state: "streaming".into(),
            ..CaptureRecord::default()
        };
        assert!(is_live(None, &record));
        let done = CaptureRecord {
            is_sse: Some(true),
            state: "complete".into(),
            ..CaptureRecord::default()
        };
        assert!(!is_live(None, &done));
        assert!(!is_live(
            None,
            &CaptureRecord {
                state: "streaming".into(),
                ..CaptureRecord::default()
            }
        ));
    }

    #[test]
    fn event_sequence_numbers_never_duplicate_row_zero() {
        let mk = |sequence| SseEvent {
            event: None,
            data: None,
            id: None,
            retry: None,
            raw: None,
            raw_base64: None,
            dispatch: None,
            sequence,
            received_at: None,
            gap_ms: None,
            forwarded: None,
            forwarded_at: None,
            processed_at: None,
            timing_deferred: None,
            extra: Default::default(),
        };
        let zero_based = vec![mk(0), mk(1), mk(2), mk(3)];
        assert_eq!(
            (0..zero_based.len())
                .map(|i| event_sequence_number(&zero_based, i))
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        let one_based = vec![mk(1), mk(2), mk(3)];
        assert_eq!(
            (0..one_based.len())
                .map(|i| event_sequence_number(&one_based, i))
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        let window_tail = vec![mk(101), mk(102)];
        assert_eq!(
            (0..window_tail.len())
                .map(|i| event_sequence_number(&window_tail, i))
                .collect::<Vec<_>>(),
            vec![101, 102]
        );
        let omitted = vec![mk(0), mk(0), mk(0)];
        assert_eq!(
            (0..omitted.len())
                .map(|i| event_sequence_number(&omitted, i))
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
    }
}
