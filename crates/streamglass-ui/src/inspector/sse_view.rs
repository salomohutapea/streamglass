//! SSE tab, laid out like DevTools' EventStream view.
//!
//! A compact list of the newest [`PAGE`] events with "Earlier (N)" pagination: one line per event
//! with sequence, type badge, a data preview, the gap since the previous event, the receive time
//! and a delivery dot. A slim status strip (state, event count, last-event age or duration) tops
//! the tab; the full timing breakdown (headers, first event, gap statistics) lives in Overview ▸
//! SSE stream ([`InspectorPanel::render_sse_timing`]). Below the list, a detail pane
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
    FontWeight, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Role,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Window, canvas, div,
    pulsating_between,
};
use streamglass_core::{CaptureRecord, SseEvent, SseStatus, StateRow};

use super::panel::{BelowSplitGhost, SseDetailDrag};
use super::waterfall::{self, GapInput, format_ms};
use super::{CodeViewer, InspectorPanel, ui};
use crate::state::{InspectorTab, format_request_time, started_at_ms};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, metrics, motion as theme_motion, radii,
    space, typography,
};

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

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// Status dot; live streams emit an expanding pulse ring, pending streams breathe softly.
fn status_dot(tone: Tone, pulse_id: &'static str, palette: &StreamglassPalette) -> AnyElement {
    let color = tone.color(palette);
    match tone {
        Tone::Live => div()
            .relative()
            .size(px(8.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(crate::components::motion::pulse_ring(color, pulse_id, 4.0))
            .child(div().size(px(7.0)).rounded_full().bg(color.to_hsla()))
            .into_any_element(),
        Tone::Pending => crate::components::motion::pulse(
            div()
                .size(px(8.0))
                .flex_shrink_0()
                .rounded_full()
                .border_1()
                .border_color(color.to_hsla()),
            pulse_id,
            Animation::new(Duration::from_millis(theme_motion::SSE_PULSE_MS))
                .with_easing(pulsating_between(0.35, 1.0)),
            0.7,
            |dot, delta| dot.opacity(delta),
        ),
        Tone::Done | Tone::Warn | Tone::Bad => div()
            .size(px(7.0))
            .flex_shrink_0()
            .rounded_full()
            .bg(color.to_hsla())
            .into_any_element(),
    }
}

/// Compact styled badge for an SSE event type (`message`, `error`, or custom event name).
fn event_type_badge(
    event_type: &str,
    selected: bool,
    palette: &StreamglassPalette,
) -> gpui_kit::Div {
    let lower = event_type.to_ascii_lowercase();
    let is_default = lower == "message";
    let is_error = lower.contains("error");
    let (fg, bg, border) = if is_error {
        (
            palette.danger,
            palette.danger.mix(palette.bg, 10.0),
            palette.danger.mix(palette.line, 38.0),
        )
    } else if !is_default {
        (
            palette.accent,
            palette.accent.mix(palette.bg, 10.0),
            palette.accent.mix(palette.line, 38.0),
        )
    } else if selected {
        (
            palette.selection_text,
            palette.selection_hover.opacity(0.65),
            palette.selection_border.opacity(0.55),
        )
    } else {
        (palette.text_secondary, palette.raised, palette.line)
    };
    div()
        .flex_none()
        .max_w(px(140.0))
        .overflow_hidden()
        .text_ellipsis()
        .px(px(space::SM))
        .py(px(1.0)) // optical fit inside 26px row
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(border.to_hsla())
        .bg(bg.to_hsla())
        .text_size(px(10.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(fg.to_hsla())
        .child(SharedString::from(event_type.to_string()))
}

/// Compute per-event gaps and the 3x-median long-gap threshold for `record`.
fn compute_event_gaps(record: &CaptureRecord) -> (Vec<Option<f64>>, f64) {
    let inputs: Vec<GapInput> = record
        .events
        .iter()
        .map(|e| GapInput {
            received_at: e.received_at,
            gap_ms: e.gap_ms,
        })
        .collect();
    let headers_at_ms = record
        .sse_diagnostics
        .as_ref()
        .and_then(|d| d.headers_at)
        .and_then(started_at_ms);
    let gaps = waterfall::event_gaps(&inputs, headers_at_ms);
    let finite: Vec<f64> = gaps
        .iter()
        .copied()
        .flatten()
        .filter(|g| g.is_finite())
        .collect();
    let threshold = waterfall::long_gap_threshold(&finite);
    (gaps, threshold)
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
/// Width of the sequence `#` column.
const SEQ_W: f32 = 42.0;
/// Width of the Gap (`+Δ`) column when wide enough (fits warning icon + `+999.99 ms`).
const GAP_W: f32 = 82.0;
/// Width of the Time column.
const TIME_W: f32 = 92.0;
/// Below this Response-pane content width the Time column is hidden.
const NARROW_W: f32 = 420.0;
/// Above this Response-pane content width the Gap column is also shown alongside Time.
const WIDE_W: f32 = 560.0;
/// Smallest SSE detail pane (meta line + the viewer's 140px minimum).
const DETAIL_MIN_H: f32 = 170.0;
/// Space kept for the list (header row + a few rows) when dragging the detail pane up.
const LIST_MIN_H: f32 = 96.0;
/// Detail height when the SSE tab is inside a scrolling pane and hasn't been resized.
const DETAIL_DEFAULT_H: f32 = 240.0;
/// Hit height of the list / detail splitter.
const SPLIT_HANDLE_H: f32 = 6.0;

/// Progressive visibility for optional SSE detail meta-bar metadata as the Response pane narrows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SseMetaVisibility {
    pub show_received: bool,
    pub show_id: bool,
    pub show_size: bool,
}

/// Decide which secondary metadata items fit in the SSE detail bar alongside the pinned actions.
#[must_use]
pub fn sse_meta_visibility(pane_width: Option<f32>) -> SseMetaVisibility {
    match pane_width {
        None => SseMetaVisibility {
            show_received: true,
            show_id: true,
            show_size: true,
        },
        Some(w) => SseMetaVisibility {
            show_received: w >= 540.0,
            show_id: w >= 460.0,
            show_size: w >= 360.0,
        },
    }
}

/// Clamp a saved SSE detail height so shrinking the window or pane never crushes the event list.
#[must_use]
pub fn clamp_detail_height(height: f32, container_height: Option<f32>) -> f32 {
    match container_height {
        Some(total) => {
            let max = (total - LIST_MIN_H - SPLIT_HANDLE_H).max(DETAIL_MIN_H);
            height.clamp(DETAIL_MIN_H, max)
        }
        None => height.max(DETAIL_MIN_H),
    }
}

/// Compute the next selected event index for keyboard navigation inside the SSE event list.
///
/// Returns `None` if `key` is not a handled navigation key, `Some(None)` to clear the pin and
/// follow the latest event (`Escape`), or `Some(Some(index))` to pin that event.
#[must_use]
pub fn sse_list_nav_index(
    key: &str,
    current: usize,
    first: usize,
    len: usize,
) -> Option<Option<usize>> {
    if len == 0 || first >= len {
        return None;
    }
    let last = len - 1;
    let clamped = current.clamp(first, last);
    match key {
        "up" => Some(Some(clamped.saturating_sub(1).max(first))),
        "down" => Some(Some((clamped + 1).min(last))),
        "home" => Some(Some(first)),
        "end" => Some(Some(last)),
        "enter" => Some(Some(clamped)),
        "escape" => Some(None),
        _ => None,
    }
}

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
        let row = self.row(self.store.read(cx));
        let is_sse = record.is_sse_record() || row.is_some_and(|r| r.is_sse);
        let stream_status = status(row, record);
        let (status_label, status_tone, status_desc) = status_info(stream_status);
        let live = is_sse && !stream_status.is_ended();

        let pane_width = self.response_pane_width();
        let pane_height_state = window.use_keyed_state("sse-pane-height", cx, |_, _| None::<f32>);
        let measured_height = *pane_height_state.read(cx);

        let status_strip = is_sse.then(|| {
            let default = Default::default();
            let d = record.sse_diagnostics.as_ref().unwrap_or(&default);
            let count = if d.event_count > 0 {
                d.event_count
            } else if record.event_count > 0 {
                record.event_count
            } else {
                record.events.len() as u64
            };
            let count_label = if count == 1 {
                "1 event".to_string()
            } else {
                format!("{} events", group_thousands(count))
            };
            let at = |value: Option<f64>| value.and_then(started_at_ms);
            let timing_note = if live {
                (stream_status != SseStatus::Connecting)
                    .then(|| at(d.last_event_at).or(at(d.headers_at)))
                    .flatten()
                    .map(|last| format!("Last event {} ago", format_ms((now_ms() - last).max(0.0))))
            } else {
                match (
                    at(d.ended_at.or(record.ended_at)),
                    started_at_ms(record.started_at),
                ) {
                    (Some(end), Some(start)) => {
                        Some(format!("Duration {}", format_ms((end - start).max(0.0))))
                    }
                    _ => None,
                }
            };
            let show_timing = pane_width.is_none_or(|w| w >= 420.0);
            let status_tooltip = if !show_timing {
                if let Some(note) = &timing_note {
                    format!("{status_desc} ({note})")
                } else {
                    status_desc.to_string()
                }
            } else {
                status_desc.to_string()
            };
            div()
                .flex_none()
                .h(px(28.0))
                .px(px(space::LG))
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(space::MD))
                .bg(palette.raised.opacity(0.35).to_hsla())
                .border_b_1()
                .border_color(palette.line_subtle.to_hsla())
                .text_size(px(11.0))
                .child(
                    div()
                        .id("sse-tab-status")
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(status_tone.color(&palette).to_hsla())
                        .tooltip(move |window, cx| {
                            Tooltip::new(status_tooltip.clone()).build(window, cx)
                        })
                        .child(status_dot(status_tone, "sse-tab-live-pulse", &palette))
                        .child(div().min_w_0().truncate().child(status_label)),
                )
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_color(palette.muted.to_hsla())
                        .child(SharedString::from(count_label)),
                )
                .child(div().flex_1().min_w_0())
                .when(show_timing, |strip| {
                    strip.children(timing_note.map(|note| {
                        ui::mono(note, cx)
                            .flex_none()
                            .whitespace_nowrap()
                            .text_size(px(10.5))
                            .text_color(palette.muted.to_hsla())
                    }))
                })
        });

        let spilled_banner = record
            .events_file
            .as_deref()
            .filter(|s| !s.is_empty())
            .filter(|_| !self.spilled_events_loaded)
            .map(|_| {
                let spilled = record.spilled_event_count.unwrap_or_else(|| {
                    record
                        .event_count
                        .saturating_sub(record.events.len() as u64)
                });
                let summary = if let Some(err) = &self.spilled_events_error {
                    format!("Failed to load spilled SSE events: {err}")
                } else {
                    format!(
                        "Showing {} of {} events ({} stored on disk).",
                        record.events.len(),
                        record.event_count,
                        spilled,
                    )
                };
                let loading = self.spilled_events_loading;
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(space::SM))
                    .px(px(space::LG))
                    .py(px(space::SM))
                    .bg(palette.accent.mix(palette.bg, 8.0).to_hsla())
                    .border_b_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(ui::icon(IconName::HardDrive, 12.0, palette.accent))
                            .child(
                                ui::selectable_muted("sse-spilled-notice", summary, &palette)
                                    .text_size(px(11.0)),
                            ),
                    )
                    .child(
                        Button::new("sse-load-all-events")
                            .xsmall()
                            .label(if loading {
                                "Loading"
                            } else {
                                "Load all events"
                            })
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.load_spilled_events(cx);
                            })),
                    )
            });

        let height_probe = {
            let state = pane_height_state.clone();
            canvas(
                move |bounds, _window, cx| {
                    let h = crate::zoom::logical(bounds.size.height);
                    let changed = state.read(cx).is_none_or(|prev| (prev - h).abs() > 0.5);
                    if changed && h > 0.0 {
                        state.update(cx, |slot, cx| {
                            *slot = Some(h);
                            cx.notify();
                        });
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full()
        };
        let fields = self.render_custom_fields(InspectorTab::Events, cx);
        let root = div()
            .relative()
            .min_w_0()
            .flex()
            .flex_col()
            .when(fill, |d| d.size_full().min_h_0())
            .child(height_probe)
            .children(status_strip)
            .children(spilled_banner);
        if record.events.is_empty() {
            self.sse_list.detail = None;
            self.sse_list.detail_index = None;
            let empty_el: AnyElement = if live {
                div()
                    .flex_1()
                    .min_h(px(120.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(px(space::SM))
                    .px(px(space::XL))
                    .py(px(space::XXXL))
                    .text_center()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(status_dot(status_tone, "sse-empty-live-pulse", &palette))
                            .child(
                                div()
                                    .text_size(px(typography::BASE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text.to_hsla())
                                    .child("Waiting for SSE events"),
                            ),
                    )
                    .child(
                        div()
                            .max_w(px(280.0))
                            .text_size(px(11.0))
                            .text_color(palette.muted.to_hsla())
                            .child("Events will appear here as the server streams them."),
                    )
                    .into_any_element()
            } else {
                ui::empty_state(
                    IconName::Radio,
                    Some("No SSE events"),
                    "No server-sent events were captured in this request.",
                    &palette,
                )
                .into_any_element()
            };
            return root
                .child(
                    div()
                        .when(fill, |d| d.flex_1().min_h_0())
                        .p(px(space::LG))
                        .flex()
                        .flex_col()
                        .gap(px(space::MD))
                        .child(empty_el)
                        .children(fields),
                )
                .into_any_element();
        }
        let (gaps, long_threshold) = compute_event_gaps(record);
        let list = self.render_event_list(
            record,
            &gaps,
            long_threshold,
            pane_width,
            fill,
            fields,
            window,
            cx,
        );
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
        let detail = self.render_event_detail(
            record,
            &gaps,
            long_threshold,
            pane_width,
            measured_height,
            fill,
            window,
            cx,
        );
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

    /// Overview ▸ SSE stream for an SSE capture: how the stream ended, counts, and its timing
    /// (headers, first event, duration or time since the last event, gaps between events).
    /// `None` for non-SSE captures.
    pub(crate) fn render_sse_timing(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let row = self.row(self.store.read(cx));
        if !(record.is_sse_record() || row.is_some_and(|r| r.is_sse)) {
            return None;
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let status = status(row, record);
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
            .map(|s| (s.min_ms, s.avg_ms, s.p95_ms, s.max_ms))
            .or_else(|| {
                let retained: Vec<f64> = events.iter().filter_map(|e| e.gap_ms).collect();
                waterfall::gap_summary(&retained).map(|s| (s.min_ms, s.avg_ms, s.p95_ms, s.max_ms))
            });

        let status_row = ui::dl_row_element(
            ui::selectable_text("sse-tm-status-k", "Stream").into_any_element(),
            div()
                .id("sse-status")
                .flex()
                .items_center()
                .gap(px(space::SM))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(tone.color(&palette).to_hsla())
                .tooltip(move |window, cx| Tooltip::new(description).build(window, cx))
                .child(status_dot(tone, "sse-overview-live-pulse", &palette))
                .child(ui::selectable_text("sse-pill-label", label))
                .into_any_element(),
            &palette,
        );
        let mut rows = vec![status_row];
        if let Some(detail) = detail {
            rows.push(ui::selectable_dl_row(
                "sse-tm-detail",
                "End detail",
                detail,
                &palette,
            ));
        }
        rows.push(ui::selectable_dl_row(
            "sse-tm-events",
            "Events",
            group_thousands(count),
            &palette,
        ));
        if let Some(bytes) = d.event_bytes {
            rows.push(ui::selectable_dl_row(
                "sse-tm-bytes",
                "Event bytes",
                group_thousands(bytes),
                &palette,
            ));
        }
        if let Some(headers) = since_start(at(d.headers_at)) {
            rows.push(ui::selectable_dl_row(
                "sse-tm-headers",
                "Headers",
                headers,
                &palette,
            ));
        }
        if let Some(first) = since_start(at(d.first_event_at)) {
            rows.push(ui::selectable_dl_row(
                "sse-tm-first",
                "First event",
                first,
                &palette,
            ));
        }
        if live {
            let last = (status != SseStatus::Connecting)
                .then(|| at(d.last_event_at).or(at(d.headers_at)))
                .flatten();
            if let Some(last) = last {
                rows.push(ui::selectable_dl_row(
                    "sse-tm-idle",
                    "Last event",
                    format!("{} ago", format_ms((now_ms() - last).max(0.0))),
                    &palette,
                ));
            }
        } else if let Some(total) = since_start(ended) {
            rows.push(ui::selectable_dl_row(
                "sse-tm-total",
                "Duration",
                total,
                &palette,
            ));
        }
        if let Some((min, avg, p95, max)) = stats {
            rows.push(ui::selectable_dl_row(
                "sse-tm-gap",
                "Gap between events",
                format!(
                    "min {} · avg {} · p95 {} · max {}",
                    format_ms(min),
                    format_ms(avg),
                    format_ms(p95),
                    format_ms(max)
                ),
                &palette,
            ));
        }
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(space::MD))
                .child(ui::h3("SSE stream", &palette))
                .child(ui::dl_boxed(rows, &palette))
                .into_any_element(),
        )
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

    #[allow(clippy::too_many_arguments)]
    fn render_event_list(
        &mut self,
        record: &CaptureRecord,
        gaps: &[Option<f64>],
        long_threshold: f64,
        pane_width: Option<f32>,
        fill: bool,
        trailing: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let events = &record.events;
        let narrow = pane_width.is_some_and(|w| w - 20.0 <= NARROW_W);
        let wide = pane_width.is_none_or(|w| w - 20.0 >= WIDE_W);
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
        let events_len = events.len();
        let list_focus = window
            .use_keyed_state("sse-event-list-focus", cx, |_, cx| cx.focus_handle())
            .read(cx)
            .clone();
        let list_scroll = window
            .use_keyed_state("sse-event-list-scroll", cx, |_, _| ScrollHandle::new())
            .read(cx)
            .clone();
        let all_zero = events.iter().all(|e| e.sequence == 0);
        let zero_indexed = !all_zero && events.first().is_some_and(|e| e.sequence == 0);
        let show_gap = wide
            && !narrow
            && gaps[first..]
                .iter()
                .any(|g| g.is_some_and(|ms| ms.is_finite()));

        let header_row = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .h(px(metrics::COLUMN_HEADING_HEIGHT))
            .px(px(space::LG))
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.to_hsla())
            .text_size(px(typography::COLUMN_HEADING))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.text_secondary.to_hsla())
            .child(
                div()
                    .w(px(SEQ_W))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child("#"),
            )
            .child(div().flex_1().min_w_0().child("Type · data"))
            .when(show_gap, |d| {
                d.child(
                    div()
                        .w(px(GAP_W))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .child("Gap"),
                )
            })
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
            .child(div().w(px(12.0)).flex_none());

        let earlier = (first > 0).then(|| {
            div()
                .flex_none()
                .px(px(space::LG))
                .py(px(space::XS))
                .bg(palette.raised.opacity(0.25).to_hsla())
                .border_b_1()
                .border_color(palette.line_subtle.to_hsla())
                .child(
                    Button::new("events-earlier")
                        .icon(IconName::ArrowUp)
                        .label(format!("Earlier ({first})"))
                        .ghost()
                        .xsmall()
                        .cursor_pointer()
                        .tooltip("Load earlier events from this stream")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sse_list.shown += PAGE;
                            cx.notify();
                        })),
                )
        });
        let row_hover = palette.hover.opacity(0.55).to_hsla();
        let rows: Vec<AnyElement> = events[first..]
            .iter()
            .enumerate()
            .map(|(offset, event)| {
                let index = first + offset;
                let selected = index == shown_index;
                let state = delivery(event);
                let dot = match state {
                    "Forwarded" => palette.q_ok,
                    "Suppressed" => palette.q_warn,
                    _ => palette.muted,
                };
                let sequence = sequence_number_with_flags(event, index, all_zero, zero_indexed);
                let event_type = event.event.as_deref().unwrap_or("message");
                let preview = row_preview(event);
                let gap = gaps.get(index).copied().flatten().filter(|g| g.is_finite());
                let is_long_gap = gap.is_some_and(|g| g > long_threshold);
                let accent_bar = if selected {
                    if following {
                        palette.accent.opacity(0.55)
                    } else {
                        palette.accent
                    }
                } else {
                    Color::TRANSPARENT
                };
                let seq_color = if selected {
                    palette.selection_muted
                } else {
                    palette.muted
                };
                let preview_color = if preview.is_empty() {
                    if selected {
                        palette.selection_muted
                    } else {
                        palette.muted
                    }
                } else if selected {
                    palette.selection_text
                } else {
                    palette.text_secondary
                };
                let time_color = if selected {
                    palette.selection_muted
                } else {
                    palette.muted
                };
                let preview_text = if preview.is_empty() {
                    "(empty)".to_string()
                } else {
                    preview
                };
                div()
                    .id(SharedString::from(format!("event-row-{index}")))
                    .relative()
                    .flex()
                    .items_center()
                    .gap(px(space::MD))
                    .h(px(ROW_H))
                    .flex_none()
                    .px(px(space::LG))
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
                    .when(!selected && offset % 2 == 1, |d| {
                        d.bg(palette.raised.opacity(0.20).to_hsla())
                    })
                    .when(!selected, |d| d.hover(move |s| s.bg(row_hover)))
                    .on_click(cx.listener(move |this, _, _, cx| this.select_event(index, cx)))
                    // 2px inset left accent indicator matching `--traffic-selection`.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(px(2.0))
                            .bg(accent_bar.to_hsla()),
                    )
                    .child(
                        ui::mono(sequence.to_string(), cx)
                            .w(px(SEQ_W))
                            .flex_none()
                            .flex()
                            .justify_end()
                            .text_size(px(10.5))
                            .text_color(seq_color.to_hsla()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(space::MD))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .child(event_type_badge(
                                event_type,
                                selected && !following,
                                &palette,
                            ))
                            .child(
                                ui::mono(preview_text, cx)
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .text_size(px(11.0))
                                    .text_color(preview_color.to_hsla()),
                            ),
                    )
                    .when(show_gap, |d| {
                        let gap_cell: AnyElement = match gap {
                            Some(ms) if is_long_gap => div()
                                .id(SharedString::from(format!("sse-gap-{index}")))
                                .w(px(GAP_W))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(space::XXS))
                                .tooltip(|window, cx| {
                                    Tooltip::new("Long gap (>3× median between events)")
                                        .build(window, cx)
                                })
                                .child(ui::icon(
                                    IconName::TriangleAlert,
                                    10.0,
                                    palette.event_gap_long,
                                ))
                                .child(
                                    ui::mono(format!("+{}", format_ms(ms)), cx)
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(palette.event_gap_long.to_hsla()),
                                )
                                .into_any_element(),
                            Some(ms) => ui::mono(format!("+{}", format_ms(ms)), cx)
                                .w(px(GAP_W))
                                .flex_none()
                                .flex()
                                .justify_end()
                                .text_size(px(10.5))
                                .text_color(time_color.to_hsla())
                                .into_any_element(),
                            None => ui::mono("—", cx)
                                .w(px(GAP_W))
                                .flex_none()
                                .flex()
                                .justify_end()
                                .text_size(px(10.5))
                                .text_color(time_color.to_hsla())
                                .into_any_element(),
                        };
                        d.child(gap_cell)
                    })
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
                            .text_color(time_color.to_hsla()),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("sse-del-state-{index}")))
                            .w(px(12.0))
                            .flex_none()
                            .flex()
                            .justify_center()
                            .tooltip(move |window, cx| Tooltip::new(state).build(window, cx))
                            .child(div().size(px(6.0)).rounded_full().bg(dot.to_hsla())),
                    )
                    .into_any_element()
            })
            .collect();
        let ring_palette = palette;
        let nav_scroll = list_scroll.clone();
        let earlier_offset = usize::from(first > 0);
        let body = div()
            .id("sse-event-list")
            .role(Role::ListBox)
            .aria_label("SSE events")
            .tab_index(0)
            .track_focus(&list_focus)
            .track_scroll(&list_scroll)
            .focus_visible(move |s| {
                s.shadow(crate::components::focus_ring_inset_shadow(&ring_palette))
            })
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                if let Some(next) =
                    sse_list_nav_index(event.keystroke.key.as_str(), shown_index, first, events_len)
                {
                    cx.stop_propagation();
                    this.sse_list.selected = next;
                    if let Some(idx) = next {
                        nav_scroll.scroll_to_item(earlier_offset + (idx - first));
                    } else if events_len > first {
                        nav_scroll.scroll_to_item(earlier_offset + (events_len - 1 - first));
                    }
                    cx.notify();
                }
            }))
            .min_w_0()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .flex()
            .flex_col()
            .when(fill, |d| d.flex_1().min_h_0())
            .when(!fill, |d| d.max_h(px(300.0)))
            .children(earlier)
            .children(rows)
            .children(trailing.map(|t| div().p(px(space::LG)).child(t)));
        div()
            .min_w_0()
            .flex()
            .flex_col()
            .when(fill, |d| d.flex_1().min_h(px(LIST_MIN_H)))
            .child(header_row)
            .child(body)
            .into_any_element()
    }

    /// The selected (or newest) event: meta line plus a read-only viewer of its data.
    #[allow(clippy::too_many_arguments)]
    fn render_event_detail(
        &mut self,
        record: &CaptureRecord,
        gaps: &[Option<f64>],
        long_threshold: f64,
        pane_width: Option<f32>,
        container_height: Option<f32>,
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
                v.set_show_copy(false);
                v.show_body(data.as_deref(), false, None, window, cx);
            });
            self.sse_list.detail_index = Some(index);
        }
        let viewer = self.sse_list.detail.clone();
        let all_zero = events.iter().all(|e| e.sequence == 0);
        let zero_indexed = !all_zero && events.first().is_some_and(|e| e.sequence == 0);
        let sequence = sequence_number_with_flags(event, index, all_zero, zero_indexed);
        let event_type = event.event.as_deref().unwrap_or("message");
        let size = event.data.as_deref().map_or(0, str::len) as u64;
        let received = event.received_at.map(format_request_time);
        let event_id = event.id.clone().filter(|id| !id.is_empty());
        let gap = gaps.get(index).copied().flatten().filter(|g| g.is_finite());
        let is_long_gap = gap.is_some_and(|g| g > long_threshold);
        let state = delivery(event);
        let state_color = match state {
            "Forwarded" => palette.q_ok,
            "Suppressed" => palette.q_warn,
            _ => palette.muted,
        };
        let copy_text = event.data.clone().unwrap_or_default();
        let vis = sse_meta_visibility(pane_width);
        let id_hover = palette.hover.to_hsla();
        let meta_left = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .child(
                        ui::mono(format!("#{sequence}"), cx)
                            .text_size(px(10.5))
                            .text_color(palette.muted.to_hsla()),
                    )
                    .child(event_type_badge(event_type, false, &palette)),
            )
            .when(vis.show_size, |d| {
                d.child(
                    ui::mono(format!("{} B", group_thousands(size)), cx)
                        .flex_none()
                        .text_size(px(10.5)),
                )
            })
            .when(vis.show_id, |d| {
                d.children(event_id.clone().map(|id| {
                    let tip = format!("{id} — click to copy");
                    let copy_id = id.clone();
                    ui::mono(format!("id: {id}"), cx)
                        .id("sse-detail-id")
                        .min_w_0()
                        .max_w(px(140.0))
                        .overflow_hidden()
                        .text_ellipsis()
                        .whitespace_nowrap()
                        .px(px(space::XS))
                        .rounded(px(radii::BADGE))
                        .text_size(px(10.5))
                        .text_color(palette.muted.to_hsla())
                        .cursor_pointer()
                        .hover(move |s| s.bg(id_hover))
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_id.clone()));
                            this.toast("Copied event ID".into(), cx);
                        }))
                }))
            })
            .children(gap.map(|ms| {
                if is_long_gap {
                    div()
                        .id("sse-detail-gap")
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(space::XXS))
                        .tooltip(|window, cx| {
                            Tooltip::new("Long gap (>3× median between events)").build(window, cx)
                        })
                        .child(ui::icon(
                            IconName::TriangleAlert,
                            10.0,
                            palette.event_gap_long,
                        ))
                        .child(
                            ui::mono(format!("+{}", format_ms(ms)), cx)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.event_gap_long.to_hsla()),
                        )
                        .into_any_element()
                } else {
                    ui::mono(format!("+{}", format_ms(ms)), cx)
                        .flex_none()
                        .text_size(px(10.5))
                        .text_color(palette.muted.to_hsla())
                        .into_any_element()
                }
            }))
            .when(vis.show_received, |d| {
                d.children(received.map(|t| ui::mono(t, cx).flex_none().text_size(px(10.5))))
            })
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .text_color(state_color.to_hsla())
                    .child(div().size(px(6.0)).rounded_full().bg(state_color.to_hsla()))
                    .child(state),
            );
        let meta_actions = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(space::XS))
            .when(following, |d| {
                d.child(
                    div()
                        .id("sse-detail-latest")
                        .flex_none()
                        .px(px(space::SM))
                        .py(px(1.0)) // optical fit inside 30px bar
                        .rounded(px(radii::BADGE))
                        .border_1()
                        .border_color(palette.line.to_hsla())
                        .bg(palette.raised.to_hsla())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.muted.to_hsla())
                        .tooltip(|window, cx| {
                            Tooltip::new("Showing the newest event. Click a row to pin one.")
                                .build(window, cx)
                        })
                        .child("Latest"),
                )
            })
            .when(!following, |d| {
                d.child(
                    Button::new("sse-follow-latest")
                        .label("Follow latest")
                        .ghost()
                        .xsmall()
                        .cursor_pointer()
                        .tooltip("Resume following the newest event")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sse_list.selected = None;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("sse-detail-copy")
                    .icon(IconName::Copy)
                    .label("Copy")
                    .ghost()
                    .xsmall()
                    .cursor_pointer()
                    .tooltip("Copy event data")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                        this.toast("Copied event data".into(), cx);
                    })),
            );
        let meta = div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(space::MD))
            .h(px(30.0))
            .px(px(space::LG))
            .bg(palette.raised.opacity(0.45).to_hsla())
            .border_b_1()
            .border_color(palette.line_subtle.to_hsla())
            .text_size(px(11.0))
            .text_color(palette.text_secondary.to_hsla())
            .overflow_hidden()
            .child(meta_left)
            .child(meta_actions);
        let height = if fill {
            self.sse_detail_height
                .map(|h| clamp_detail_height(h, container_height))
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
    fn detail_height_reclamps_on_container_shrink() {
        assert_eq!(clamp_detail_height(450.0, None), 450.0);
        assert_eq!(clamp_detail_height(100.0, None), DETAIL_MIN_H);
        assert_eq!(
            clamp_detail_height(450.0, Some(360.0)),
            360.0 - LIST_MIN_H - SPLIT_HANDLE_H
        );
        assert_eq!(clamp_detail_height(450.0, Some(200.0)), DETAIL_MIN_H);
    }

    #[test]
    fn meta_visibility_hides_secondary_items_progressively() {
        let wide = sse_meta_visibility(Some(600.0));
        assert!(wide.show_received && wide.show_id && wide.show_size);
        let medium = sse_meta_visibility(Some(500.0));
        assert!(!medium.show_received && medium.show_id && medium.show_size);
        let narrow = sse_meta_visibility(Some(400.0));
        assert!(!narrow.show_received && !narrow.show_id && narrow.show_size);
        let tiny = sse_meta_visibility(Some(320.0));
        assert!(!tiny.show_received && !tiny.show_id && !tiny.show_size);
    }

    #[test]
    fn sse_list_keyboard_navigation_bounds() {
        assert_eq!(sse_list_nav_index("up", 10, 10, 20), Some(Some(10)));
        assert_eq!(sse_list_nav_index("up", 15, 10, 20), Some(Some(14)));
        assert_eq!(sse_list_nav_index("down", 19, 10, 20), Some(Some(19)));
        assert_eq!(sse_list_nav_index("down", 15, 10, 20), Some(Some(16)));
        assert_eq!(sse_list_nav_index("home", 15, 10, 20), Some(Some(10)));
        assert_eq!(sse_list_nav_index("end", 12, 10, 20), Some(Some(19)));
        assert_eq!(sse_list_nav_index("enter", 12, 10, 20), Some(Some(12)));
        assert_eq!(sse_list_nav_index("escape", 12, 10, 20), Some(None));
        assert_eq!(sse_list_nav_index("space", 12, 10, 20), None);
        assert_eq!(sse_list_nav_index("up", 0, 0, 0), None);
    }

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
