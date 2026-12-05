//! SSE tab, laid out like DevTools' EventStream view.
//!
//! A one-line summary (status with a live pulse, counts, first event, duration or time since the
//! last event, gap statistics) sits above a compact list of the newest [`PAGE`] events with
//! "Earlier (N)" pagination. Each row is one line: sequence, type, a data preview, the gap to the
//! previous event as a bar, the receive time and a delivery dot. Below the list, a detail pane
//! shows the selected event (or the newest one while nothing is pinned) in one read-only
//! [`CodeViewer`], so long streams never create an editor per row.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnyElement, AppContext as _, ClickEvent, ClipboardItem, Context, DragMoveEvent,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div, pulsating_between,
};
use streamglass_core::{CaptureRecord, SseEvent, SseStatus, StateRow};

use super::panel::{BelowSplitGhost, SseDetailDrag};
use super::waterfall::{self, GapInput, format_ms};
use super::{CodeViewer, InspectorPanel, ui};
use crate::state::{InspectorTab, format_request_time, started_at_ms};
use crate::theme::{ActiveStreamglassTheme, Color, StreamglassPalette, typography};

/// Events per page of the list (newest first page, "Earlier" adds another).
pub const PAGE: usize = 500;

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
        crate::components::motion::pulse(
            dot,
            "sse-live-pulse",
            Animation::new(Duration::from_millis(1600)).with_easing(pulsating_between(0.35, 1.0)),
            0.7,
            |dot, delta| dot.opacity(delta),
        )
    } else {
        dot.into_any_element()
    }
}

/// One-line preview for a list row: whitespace collapsed, cut at [`ROW_PREVIEW`] characters.
#[must_use]
pub fn row_preview(event: &SseEvent) -> String {
    let text = event.data.as_deref().unwrap_or_default();
    let mut out = String::new();
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() >= ROW_PREVIEW {
            break;
        }
    }
    match out.char_indices().nth(ROW_PREVIEW) {
        Some((cut, _)) => format!("{}…", &out[..cut]),
        None => out,
    }
}

/// Characters of a one-line row preview.
pub const ROW_PREVIEW: usize = 240;
/// Height of one event row.
const ROW_H: f32 = 26.0;
/// Width of the Gap column (bar + value).
const GAP_W: f32 = 84.0;
/// Width of the Time column.
const TIME_W: f32 = 92.0;
/// Below this content width the Time column is hidden.
const NARROW_W: f32 = 420.0;
/// Smallest SSE detail pane (meta line + the viewer's 140px minimum).
const DETAIL_MIN_H: f32 = 170.0;
/// Space kept for the list (header row + a few rows) when dragging the detail pane up.
const LIST_MIN_H: f32 = 96.0;
/// Detail height when the SSE tab is inside a scrolling pane and hasn't been resized.
const DETAIL_DEFAULT_H: f32 = 240.0;
/// Hit height of the list / detail splitter.
const SPLIT_HANDLE_H: f32 = 6.0;

/// Detail pane height for a drag to `pointer_y` in a container spanning `top..bottom`.
#[must_use]
pub fn detail_height_for_drag(pointer_y: f32, top: f32, bottom: f32) -> f32 {
    let max = (bottom - top - LIST_MIN_H - SPLIT_HANDLE_H).max(DETAIL_MIN_H);
    (bottom - pointer_y).clamp(DETAIL_MIN_H, max)
}

impl InspectorPanel {
    /// SSE tab: a one-line stream summary, a compact event list and a detail pane for the
    /// selected event (DevTools EventStream style). `fill` lays it out to fill the response pane;
    /// otherwise the list scrolls inside a bounded box and the detail sizes to its content.
    pub(crate) fn render_events(
        &mut self,
        record: &CaptureRecord,
        fill: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let summary = self.render_sse_summary(record, cx);
        let warning = record.capture_warning.clone().map(|w| {
            div()
                .flex_none()
                .px(px(10.0))
                .py(px(5.0))
                .border_b_1()
                .border_color(palette.line_subtle.to_hsla())
                .child(ui::selectable_muted("sse-capture-warning", w, &palette).text_size(px(11.0)))
        });
        let fields = self.render_custom_fields(InspectorTab::Events, cx);
        let root = div()
            .min_w_0()
            .flex()
            .flex_col()
            .when(fill, |d| d.size_full().min_h_0())
            .child(summary)
            .children(warning);
        if record.events.is_empty() {
            self.sse_list.detail = None;
            self.sse_list.detail_index = None;
            let live = is_live(self.row(self.store.read(cx)), record);
            return root
                .child(
                    div()
                        .when(fill, |d| d.flex_1().min_h_0())
                        .p(px(10.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(ui::empty_state(
                            IconName::Radio,
                            None,
                            if live {
                                "No events yet."
                            } else {
                                "No SSE events in this request."
                            },
                            &palette,
                        ))
                        .children(fields),
                )
                .into_any_element();
        }
        let list = self.render_event_list(record, fill, fields, cx);
        // The splitter only works when the tab fills the pane: in a scrolling pane the list has a
        // fixed height, so there is nothing to trade space with.
        let splitter = if fill {
            self.render_detail_splitter(cx)
        } else {
            div()
                .h(px(1.0))
                .bg(palette.line.to_hsla())
                .into_any_element()
        };
        let detail = self.render_event_detail(record, fill, window, cx);
        root.on_drag_move(cx.listener(Self::on_detail_drag_move))
            .on_drop(cx.listener(|this, _: &SseDetailDrag, _, cx| {
                this.sse_detail_dragging = false;
                cx.notify();
            }))
            .child(list)
            .child(splitter)
            .child(detail)
            .into_any_element()
    }

    fn on_detail_drag_move(
        &mut self,
        event: &DragMoveEvent<SseDetailDrag>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let top = crate::zoom::logical(event.bounds.top());
        let bottom = crate::zoom::logical(event.bounds.bottom());
        let pointer = crate::zoom::logical(event.event.position.y);
        let next = detail_height_for_drag(pointer, top, bottom);
        self.sse_detail_dragging = true;
        if self
            .sse_detail_height
            .is_none_or(|h| (h - next).abs() > 0.5)
        {
            self.sse_detail_height = Some(next);
            cx.notify();
        }
    }

    /// Drag to resize the detail pane; double-click resets it.
    fn render_detail_splitter(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = palette.accent.to_hsla();
        let line = if self.sse_detail_dragging {
            accent
        } else {
            palette.line.to_hsla()
        };
        div()
            .id("sse-detail-splitter")
            .h(px(SPLIT_HANDLE_H))
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .cursor_row_resize()
            .group("sse-detail-splitter")
            .on_drag(SseDetailDrag, |_, _, _, cx| cx.new(|_| BelowSplitGhost))
            .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                if event.click_count() >= 2 {
                    this.sse_detail_height = None;
                    cx.notify();
                }
            }))
            .tooltip(|window, cx| {
                Tooltip::new("Drag to resize. Double-click to reset.").build(window, cx)
            })
            .child(
                div()
                    .h(px(1.0))
                    .w_full()
                    .bg(line)
                    .group_hover("sse-detail-splitter", move |s| s.h(px(2.0)).bg(accent)),
            )
            .into_any_element()
    }

    /// Status, counts, timing and gap statistics on one wrapping line.
    fn render_sse_summary(&self, record: &CaptureRecord, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let status = status(self.row(self.store.read(cx)), record);
        let (label, tone, description) = status_info(status);
        let live = matches!(tone, Tone::Pending | Tone::Live);
        let default = Default::default();
        let d = record.sse_diagnostics.as_ref().unwrap_or(&default);
        let start = started_at_ms(record.started_at);
        let at = |value: Option<f64>| value.and_then(started_at_ms);
        let since_start = |time: Option<f64>| match (time, start) {
            (Some(t), Some(s)) => Some(format_ms((t - s).max(0.0))),
            _ => None,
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
        let stats = d
            .gap_stats
            .as_ref()
            .filter(|s| s.count > 0)
            .map(|s| (s.avg_ms, s.p95_ms, s.max_ms))
            .or_else(|| {
                let retained: Vec<f64> = events.iter().filter_map(|e| e.gap_ms).collect();
                waterfall::gap_summary(&retained).map(|s| (s.avg_ms, s.p95_ms, s.max_ms))
            });
        let idle = (live && status != SseStatus::Connecting)
            .then(|| at(d.last_event_at).or(at(d.headers_at)))
            .flatten()
            .map(|last| format!("{} ago", format_ms((now_ms() - last).max(0.0))));

        let mut items: Vec<(&'static str, &'static str, String)> =
            vec![("sse-sum-events", "Events", group_thousands(count))];
        if let Some(bytes) = d.event_bytes {
            items.push(("sse-sum-bytes", "Bytes", group_thousands(bytes)));
        }
        if let Some(first) = since_start(at(d.first_event_at)) {
            items.push(("sse-sum-first", "First event", first));
        }
        if live {
            if let Some(idle) = idle {
                items.push(("sse-sum-idle", "Last event", idle));
            }
        } else if let Some(total) = since_start(ended) {
            items.push(("sse-sum-total", "Duration", total));
        }
        if let Some((avg, p95, max)) = stats {
            items.push((
                "sse-sum-gap",
                "Gap",
                format!(
                    "avg {} · p95 {} · max {}",
                    format_ms(avg),
                    format_ms(p95),
                    format_ms(max)
                ),
            ));
        }
        let status_chip = div()
            .id("sse-status")
            .flex()
            .items_center()
            .gap(px(6.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(tone.color(&palette).to_hsla())
            .tooltip(move |window, cx| Tooltip::new(description).build(window, cx))
            .child(status_dot(tone, &palette))
            .child(ui::selectable_text("sse-pill-label", label));
        div()
            .id("sse-summary")
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(14.0))
            .gap_y(px(4.0))
            .px(px(10.0))
            .py(px(7.0))
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .text_size(px(11.0))
            .child(status_chip)
            .children(detail.map(|t| {
                ui::selectable_muted("sse-detail", t, &palette)
                    .text_size(px(11.0))
                    .max_w_full()
            }))
            .children(items.into_iter().map(|(id, key, value)| {
                div()
                    .flex()
                    .items_baseline()
                    .gap(px(5.0))
                    .child(ui::muted(key, &palette).text_size(px(11.0)))
                    .child(ui::selectable_mono(id, value, cx).text_size(px(11.0)))
            }))
            .into_any_element()
    }

    fn select_event(&mut self, index: usize, cx: &mut Context<Self>) {
        // Clicking the selected row again goes back to following the newest event.
        self.sse_list.selected = if self.sse_list.selected == Some(index) {
            None
        } else {
            Some(index)
        };
        cx.notify();
    }

    fn render_event_list(
        &mut self,
        record: &CaptureRecord,
        fill: bool,
        trailing: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let events = &record.events;
        let narrow = self.panel_width.is_some_and(|w| w - 20.0 <= NARROW_W);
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
        let max_gap = finite.iter().copied().fold(0.0_f64, f64::max);
        let first = events.len().saturating_sub(self.sse_list.shown);
        if self
            .sse_list
            .selected
            .is_some_and(|i| i < first || i >= events.len())
        {
            self.sse_list.selected = None;
        }
        let shown_index = self.sse_list.selected.unwrap_or(events.len() - 1);
        let following = self.sse_list.selected.is_none();
        let all_zero = events.iter().all(|e| e.sequence == 0);
        let zero_indexed = !all_zero && events.first().is_some_and(|e| e.sequence == 0);

        let header_row = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.0))
            .h(px(24.0))
            .px(px(10.0))
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.opacity(0.35).to_hsla())
            .text_size(px(typography::COLUMN_HEADING))
            .text_color(palette.text_secondary.to_hsla())
            .child(div().w(px(34.0)).flex_none().child("#"))
            .child(div().flex_1().min_w_0().child("Type · data"))
            .child(
                div()
                    .w(px(GAP_W))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child("Gap"),
            )
            .when(!narrow, |d| {
                d.child(
                    div()
                        .w(px(TIME_W))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .child("Time"),
                )
            })
            .child(div().w(px(10.0)).flex_none());

        let earlier = (first > 0).then(|| {
            div().px(px(10.0)).py(px(4.0)).child(
                Button::new("events-earlier")
                    .label(format!("Earlier ({first})"))
                    .ghost()
                    .small()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sse_list.shown += PAGE;
                        cx.notify();
                    })),
            )
        });
        let rows: Vec<AnyElement> = events[first..]
            .iter()
            .enumerate()
            .map(|(offset, event)| {
                let index = first + offset;
                let selected = index == shown_index;
                let gap = gaps.get(index).copied().flatten().filter(|g| g.is_finite());
                let state = delivery(event);
                let dot = match state {
                    "Forwarded" => palette.q_ok,
                    "Suppressed" => palette.q_warn,
                    _ => palette.muted,
                };
                let sequence = sequence_number_with_flags(event, index, all_zero, zero_indexed);
                let gap_cell = div()
                    .w(px(GAP_W))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(px(6.0))
                    .children(gap.map(|g| {
                        let long = g > limit;
                        let color = if long {
                            palette.event_gap_long
                        } else {
                            palette.accent
                        };
                        let width = if max_gap > 0.0 {
                            (28.0 * g / max_gap).max(2.0) as f32
                        } else {
                            2.0
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .w(px(width))
                                    .h(px(5.0))
                                    .rounded(px(3.0))
                                    .bg(color.opacity(0.7).to_hsla()),
                            )
                            .child(ui::mono(format_ms(g), cx).text_size(px(10.5)).text_color(
                                if long {
                                    palette.event_gap_long.to_hsla()
                                } else {
                                    palette.text_secondary.to_hsla()
                                },
                            ))
                    }));
                div()
                    .id(SharedString::from(format!("event-row-{index}")))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .h(px(ROW_H))
                    .flex_none()
                    .px(px(10.0))
                    .border_b_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .cursor_pointer()
                    .when(selected, |d| {
                        d.bg(if following {
                            palette.traffic_selection.opacity(0.55).to_hsla()
                        } else {
                            palette.traffic_selection.to_hsla()
                        })
                    })
                    .when(!selected, |d| d.hover(|s| s.bg(palette.hover.to_hsla())))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_event(index, cx)))
                    .child(
                        ui::mono(sequence.to_string(), cx)
                            .w(px(34.0))
                            .flex_none()
                            .text_size(px(10.5))
                            .text_color(palette.muted.to_hsla()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(px(140.0))
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(11.5))
                                    .child(SharedString::from(
                                        event.event.clone().unwrap_or_else(|| "message".into()),
                                    )),
                            )
                            .child(
                                ui::mono(row_preview(event), cx)
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_size(px(11.0))
                                    .text_color(palette.text_secondary.to_hsla()),
                            ),
                    )
                    .child(gap_cell)
                    .when(!narrow, |d| {
                        d.child(
                            ui::mono(
                                event
                                    .received_at
                                    .map_or_else(|| "—".to_string(), format_request_time),
                                cx,
                            )
                            .w(px(TIME_W))
                            .flex_none()
                            .flex()
                            .justify_end()
                            .text_size(px(10.5))
                            .text_color(palette.muted.to_hsla()),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("sse-del-state-{index}")))
                            .w(px(10.0))
                            .flex_none()
                            .flex()
                            .justify_center()
                            .tooltip(move |window, cx| Tooltip::new(state).build(window, cx))
                            .child(div().size(px(6.0)).rounded_full().bg(dot.to_hsla())),
                    )
                    .into_any_element()
            })
            .collect();
        let body = div()
            .id("sse-event-list")
            .min_w_0()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .flex()
            .flex_col()
            .when(fill, |d| d.flex_1().min_h_0())
            .when(!fill, |d| d.max_h(px(300.0)))
            .children(earlier)
            .children(rows)
            .children(trailing.map(|t| div().p(px(10.0)).child(t)));
        div()
            .min_w_0()
            .flex()
            .flex_col()
            .when(fill, |d| d.flex_1().min_h(px(96.0)))
            .child(header_row)
            .child(body)
            .into_any_element()
    }

    /// The selected (or newest) event: meta line plus a read-only viewer of its data.
    fn render_event_detail(
        &mut self,
        record: &CaptureRecord,
        fill: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let events = &record.events;
        let following = self.sse_list.selected.is_none();
        let index = self
            .sse_list
            .selected
            .filter(|i| *i < events.len())
            .unwrap_or(events.len() - 1);
        let event = &events[index];
        if self.sse_list.detail_index != Some(index) || self.sse_list.detail.is_none() {
            let viewer = self
                .sse_list
                .detail
                .get_or_insert_with(|| cx.new(|cx| CodeViewer::new(window, cx)))
                .clone();
            let data = event.data.clone();
            viewer.update(cx, |v, cx| {
                v.set_fill_pane(true);
                v.show_body(data.as_deref(), false, None, window, cx);
            });
            self.sse_list.detail_index = Some(index);
        }
        let viewer = self.sse_list.detail.clone();
        let all_zero = events.iter().all(|e| e.sequence == 0);
        let zero_indexed = !all_zero && events.first().is_some_and(|e| e.sequence == 0);
        let sequence = sequence_number_with_flags(event, index, all_zero, zero_indexed);
        let size = event.data.as_deref().map_or(0, str::len) as u64;
        let offset = match (
            event.received_at.and_then(started_at_ms),
            started_at_ms(record.started_at),
        ) {
            (Some(r), Some(s)) => Some(format!("+{}", format_ms((r - s).max(0.0)))),
            _ => None,
        };
        let state = delivery(event);
        let state_color = match state {
            "Forwarded" => palette.q_ok,
            "Suppressed" => palette.q_warn,
            _ => palette.muted,
        };
        let copy_text = event.data.clone().unwrap_or_default();
        let meta = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(12.0))
            .h(px(28.0))
            .px(px(10.0))
            .border_b_1()
            .border_color(palette.line_subtle.to_hsla())
            .text_size(px(11.0))
            .text_color(palette.text_secondary.to_hsla())
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text.to_hsla())
                    .child(SharedString::from(format!(
                        "#{sequence} {}",
                        event.event.clone().unwrap_or_else(|| "message".into())
                    ))),
            )
            .child(ui::mono(format!("{} B", group_thousands(size)), cx).text_size(px(10.5)))
            .children(offset.map(|o| ui::mono(o, cx).text_size(px(10.5))))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .text_color(state_color.to_hsla())
                    .child(div().size(px(6.0)).rounded_full().bg(state_color.to_hsla()))
                    .child(state),
            )
            .child(div().flex_1())
            .when(following, |d| {
                d.child(
                    div()
                        .id("sse-detail-latest")
                        .px(px(6.0))
                        .rounded(px(4.0))
                        .bg(palette.raised.to_hsla())
                        .text_size(px(10.0))
                        .text_color(palette.muted.to_hsla())
                        .tooltip(|window, cx| {
                            Tooltip::new("Showing the newest event. Click a row to pin one.")
                                .build(window, cx)
                        })
                        .child("Latest"),
                )
            })
            .child(
                Button::new("sse-detail-copy")
                    .label("Copy")
                    .ghost()
                    .xsmall()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        this.toast("Copied event data".into(), cx);
                    })),
            );
        let height = if fill {
            self.sse_detail_height
        } else {
            Some(DETAIL_DEFAULT_H)
        };
        div()
            .id("sse-event-detail")
            .min_w_0()
            .flex()
            .flex_col()
            .bg(palette.raised.opacity(0.2).to_hsla())
            .map(|d| match height {
                Some(h) => d.flex_none().h(px(h.max(DETAIL_MIN_H))),
                None => d.flex_1().min_h(px(DETAIL_MIN_H)),
            })
            .child(meta)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .children(viewer),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_drag_is_clamped() {
        // Container 100..700: the list keeps 96px + the 6px handle.
        assert_eq!(detail_height_for_drag(400.0, 100.0, 700.0), 300.0);
        assert_eq!(detail_height_for_drag(650.0, 100.0, 700.0), DETAIL_MIN_H);
        assert_eq!(
            detail_height_for_drag(120.0, 100.0, 700.0),
            700.0 - 100.0 - 96.0 - 6.0
        );
    }

    #[test]
    fn row_preview_is_one_line() {
        let event = SseEvent {
            data: Some("{\n  \"n\": 1,\n  \"ok\": true\n}".into()),
            ..SseEvent::default()
        };
        assert_eq!(row_preview(&event), "{ \"n\": 1, \"ok\": true }");
        let long = SseEvent {
            data: Some("x ".repeat(400)),
            ..SseEvent::default()
        };
        let out = row_preview(&long);
        assert!(out.ends_with('…'));
        assert_eq!(out.chars().count(), ROW_PREVIEW + 1);
    }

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
