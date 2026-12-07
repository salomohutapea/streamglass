//! Timing waterfall (port of `frontend/src/timing.mjs` and `TimingDetails.tsx`).
//!
//! Segments come straight from the engine's [`TimingBreakdown`] durations (milliseconds):
//! Connect (TCP), TLS, Request, Server wait, Download and Paused. The engine already excludes
//! breakpoint pause time from Request/Download and measures Server wait from the moment the
//! request was forwarded, so pauses never inflate it; the pause shows as its own segment.
//! A reused connection has no `connectMs`/`tlsMs`, so those segments are omitted. The engine
//! does not record DNS time, so there is no DNS segment (the web UI has none either).
//!
//! Also holds the SSE gap statistics helpers shared with the Events tab.

use crate::zoom::px;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement, ParentElement as _, RenderOnce,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div, relative,
};
use streamglass_core::TimingBreakdown;

use super::http_structure::to_fixed;
use super::ui;
use crate::state::started_at_ms;
use crate::theme::{ActiveStreamglassTheme, Color, StreamglassPalette, radii, space, typography};

/// The six waterfall segments in display order (`segmentDefinitions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegmentKey {
    Connect,
    Tls,
    Request,
    Server,
    Download,
    Paused,
}

impl SegmentKey {
    pub const ALL: [SegmentKey; 6] = [
        Self::Connect,
        Self::Tls,
        Self::Request,
        Self::Server,
        Self::Download,
        Self::Paused,
    ];

    /// Engine field name (`connectMs`, …).
    pub fn field(self) -> &'static str {
        match self {
            Self::Connect => "connectMs",
            Self::Tls => "tlsMs",
            Self::Request => "requestMs",
            Self::Server => "serverMs",
            Self::Download => "downloadMs",
            Self::Paused => "pausedMs",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Connect => "Connect",
            Self::Tls => "TLS",
            Self::Request => "Request",
            Self::Server => "Server wait",
            Self::Download => "Download",
            Self::Paused => "Paused",
        }
    }

    pub fn value(self, timings: &TimingBreakdown) -> Option<f64> {
        match self {
            Self::Connect => timings.connect_ms,
            Self::Tls => timings.tls_ms,
            Self::Request => timings.request_ms,
            Self::Server => timings.server_ms,
            Self::Download => timings.download_ms,
            Self::Paused => timings.paused_ms,
        }
    }

    /// `.seg-*` colors (`timing.css:1-3`).
    pub fn color(self, palette: &StreamglassPalette) -> Color {
        let t = palette.timing;
        match self {
            Self::Connect => t.connect,
            Self::Tls => t.tls,
            Self::Request => t.request,
            Self::Server => t.server,
            Self::Download => t.download,
            Self::Paused => t.paused,
        }
    }
}

/// One positioned segment (`waterfallSegments` item).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    pub key: SegmentKey,
    pub ms: f64,
    pub offset_pct: f64,
    pub width_pct: f64,
}

/// `waterfallSegments(timings)`: finite, non-negative segments with proportional offsets.
#[must_use]
pub fn waterfall_segments(timings: Option<&TimingBreakdown>) -> Vec<Segment> {
    let Some(timings) = timings else {
        return Vec::new();
    };
    let present: Vec<(SegmentKey, f64)> = SegmentKey::ALL
        .iter()
        .filter_map(|key| {
            key.value(timings)
                .filter(|ms| ms.is_finite() && *ms >= 0.0)
                .map(|ms| (*key, ms))
        })
        .collect();
    let total: f64 = present.iter().map(|(_, ms)| ms).sum();
    let mut offset = 0.0;
    present
        .into_iter()
        .map(|(key, ms)| {
            let segment = Segment {
                key,
                ms,
                offset_pct: if total > 0.0 {
                    offset / total * 100.0
                } else {
                    0.0
                },
                width_pct: if total > 0.0 { ms / total * 100.0 } else { 0.0 },
            };
            offset += ms;
            segment
        })
        .collect()
}

/// Sum of the segment durations (the waterfall "Total").
#[must_use]
pub fn total_ms(segments: &[Segment]) -> f64 {
    segments.iter().map(|s| s.ms).sum()
}

/// `aria-label` / tooltip of the bar: `Total X: Connect Y, …`.
#[must_use]
pub fn waterfall_summary(segments: &[Segment]) -> String {
    let parts: Vec<String> = segments
        .iter()
        .map(|s| format!("{} {}", s.key.label(), format_ms(s.ms)))
        .collect();
    format!(
        "Total {}: {}",
        format_ms(total_ms(segments)),
        parts.join(", ")
    )
}

/// `formatMs`: `x.xx ms` below one second, else `x.xx s`.
#[must_use]
pub fn format_ms(ms: f64) -> String {
    if ms >= 1000.0 {
        format!("{} s", to_fixed(ms / 1000.0, 2))
    } else {
        format!("{} ms", to_fixed(ms, 2))
    }
}

// ---------------------------------------------------------------------------
// Gap statistics (`timing.mjs`)
// ---------------------------------------------------------------------------

/// `median(values)` over finite values.
#[must_use]
pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    Some(if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    })
}

/// Gaps over three times the median are flagged; with fewer than 4 gaps or a zero median
/// nothing is (`f64::INFINITY`).
#[must_use]
pub fn long_gap_threshold(gaps: &[f64]) -> f64 {
    let finite = gaps.iter().filter(|g| g.is_finite()).count();
    match median(gaps) {
        Some(middle) if finite >= 4 && middle > 0.0 => middle * 3.0,
        _ => f64::INFINITY,
    }
}

/// `gapSummary(gaps)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GapSummary {
    pub count: usize,
    pub min_ms: f64,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

/// Summary statistics over finite gap durations, or `None` when none are finite.
#[must_use]
pub fn gap_summary(gaps: &[f64]) -> Option<GapSummary> {
    let mut sorted: Vec<f64> = gaps.iter().copied().filter(|g| g.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    let p95_index = ((0.95 * n as f64).ceil() as usize).saturating_sub(1);
    Some(GapSummary {
        count: n,
        min_ms: sorted[0],
        avg_ms: sorted.iter().sum::<f64>() / n as f64,
        p95_ms: sorted[p95_index],
        max_ms: sorted[n - 1],
    })
}

/// Minimal event view for [`event_gaps`] (`receivedAt` in seconds or ms, `gapMs` from engine).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GapInput {
    pub received_at: Option<f64>,
    pub gap_ms: Option<f64>,
}

/// `eventGaps(events, headersAtMs)`: the engine gap when present, else the time since the
/// previous event (or the response headers for the first one). `NaN` mirrors the JS result
/// for an engine gap on an event without `receivedAt`, and is skipped by every consumer.
#[must_use]
pub fn event_gaps(events: &[GapInput], headers_at_ms: Option<f64>) -> Vec<Option<f64>> {
    let mut previous = headers_at_ms;
    events
        .iter()
        .map(|event| {
            let at = event.received_at.and_then(started_at_ms);
            if let Some(gap) = event.gap_ms.filter(|g| g.is_finite()) {
                previous = Some(at.unwrap_or(f64::NAN));
                return Some(gap);
            }
            let gap = match (at, previous) {
                (Some(at), Some(prev)) => Some(if prev.is_nan() {
                    f64::NAN
                } else {
                    (at - prev).max(0.0)
                }),
                _ => None,
            };
            if at.is_some() {
                previous = at;
            }
            gap
        })
        .collect()
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

/// Overview "Timing" section: a 10px proportional bar plus a legend list with exact values.
/// Renders nothing when the engine recorded no timings.
#[derive(IntoElement)]
pub struct TimingWaterfall {
    segments: Vec<Segment>,
}

impl TimingWaterfall {
    /// Builds a timing waterfall from optional engine timing breakdowns.
    #[must_use]
    pub fn new(timings: Option<&TimingBreakdown>) -> Self {
        Self {
            segments: waterfall_segments(timings),
        }
    }

    /// Returns `true` when no timing segments are available to display.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }
}

impl RenderOnce for TimingWaterfall {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        if self.segments.is_empty() {
            return div().into_any_element();
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let summary: SharedString = waterfall_summary(&self.segments).into();
        let total = total_ms(&self.segments);
        let last = self.segments.len() - 1;
        // Stacked composition bar. A 1px panel-coloured seam separates neighbours so adjacent
        // segments with similar hues stay distinguishable.
        let bar = div()
            .id("timing-waterfall")
            .h(px(12.0))
            .w_full()
            .flex()
            .rounded(px(radii::BADGE))
            .overflow_hidden()
            .bg(palette.line_subtle.to_hsla())
            .tooltip({
                let summary = summary.clone();
                move |window, cx| Tooltip::new(summary.clone()).build(window, cx)
            })
            .children(self.segments.iter().enumerate().map(|(i, segment)| {
                div()
                    .h_full()
                    .flex_shrink_0()
                    .w(relative((segment.width_pct / 100.0) as f32))
                    .bg(segment.key.color(&palette).to_hsla())
                    .when(i < last && segment.width_pct > 0.0, |d| {
                        d.border_r_1().border_color(palette.panel.to_hsla())
                    })
                    .into_any_element()
            }));
        // One row per phase: swatch + label, a track showing where the phase sits in the whole
        // request (offset and width), and the exact duration right-aligned.
        let rows: Vec<AnyElement> = self
            .segments
            .iter()
            .map(|segment| {
                let field = segment.key.field();
                let color = segment.key.color(&palette).to_hsla();
                let label = segment.key.label();
                let formatted = format_ms(segment.ms);
                let track = div()
                    .relative()
                    .flex_1()
                    .min_w(px(40.0))
                    .h(px(6.0))
                    .mt(px(space::XS))
                    .rounded(px(radii::BADGE))
                    .bg(palette.line_subtle.to_hsla())
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(relative((segment.offset_pct / 100.0) as f32))
                            .w(relative((segment.width_pct / 100.0) as f32))
                            // A phase that took almost no time stays visible as a hairline.
                            .min_w(px(2.0))
                            .rounded(px(radii::BADGE))
                            .bg(color),
                    );
                let value = div()
                    .flex()
                    .items_start()
                    .gap(px(space::MD))
                    .min_w_0()
                    .child(track)
                    .child(
                        div()
                            .w(px(76.0))
                            .flex_shrink_0()
                            .flex()
                            .justify_end()
                            .child(ui::selectable_text(
                                format!("wf-val-{field}"),
                                formatted.clone(),
                            )),
                    );
                ui::dl_row_copyable(
                    format!("wf-copy-{field}"),
                    div()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .min_w_0()
                        .child(
                            div()
                                .size(px(8.0))
                                .flex_shrink_0()
                                .rounded(px(2.0))
                                .bg(color),
                        )
                        .child(ui::selectable_text(format!("wf-lbl-{field}"), label))
                        .into_any_element(),
                    value.into_any_element(),
                    formatted,
                    format!("Copied {label} time"),
                    &palette,
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .child(
                div()
                    .flex()
                    .items_end()
                    .justify_between()
                    .child(ui::h3("Timing", &palette))
                    .child(
                        div()
                            .pb(px(space::XXS))
                            .text_size(px(typography::H3))
                            .text_color(palette.text_secondary.to_hsla())
                            .child(SharedString::from(format!("Total {}", format_ms(total)))),
                    ),
            )
            .child(bar)
            .child(ui::dl_boxed(rows, &palette))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn breakdown(
        connect: Option<f64>,
        tls: Option<f64>,
        request: f64,
        server: f64,
        download: f64,
        paused: Option<f64>,
    ) -> TimingBreakdown {
        TimingBreakdown {
            connect_ms: connect,
            tls_ms: tls,
            request_ms: Some(request),
            server_ms: Some(server),
            download_ms: Some(download),
            paused_ms: paused,
            ..TimingBreakdown::default()
        }
    }

    #[test]
    fn segment_math_is_proportional() {
        let timings = breakdown(Some(10.0), Some(30.0), 10.0, 100.0, 50.0, None);
        let segments = waterfall_segments(Some(&timings));
        let keys: Vec<SegmentKey> = segments.iter().map(|s| s.key).collect();
        assert_eq!(
            keys,
            vec![
                SegmentKey::Connect,
                SegmentKey::Tls,
                SegmentKey::Request,
                SegmentKey::Server,
                SegmentKey::Download
            ]
        );
        assert_eq!(total_ms(&segments), 200.0);
        assert_eq!(segments[0].offset_pct, 0.0);
        assert_eq!(segments[0].width_pct, 5.0);
        assert_eq!(segments[1].offset_pct, 5.0);
        assert_eq!(segments[1].width_pct, 15.0);
        assert_eq!(segments[3].offset_pct, 25.0);
        assert_eq!(segments[3].width_pct, 50.0);
        let last = segments.last().unwrap();
        assert!((last.offset_pct + last.width_pct - 100.0).abs() < 1e-9);
        assert_eq!(
            waterfall_summary(&segments),
            "Total 200.00 ms: Connect 10.00 ms, TLS 30.00 ms, Request 10.00 ms, Server wait 100.00 ms, Download 50.00 ms"
        );
    }

    #[test]
    fn reused_connection_omits_connect_and_tls() {
        let timings = breakdown(None, None, 2.0, 8.0, 0.0, None);
        let segments = waterfall_segments(Some(&timings));
        assert_eq!(
            segments.iter().map(|s| s.key).collect::<Vec<_>>(),
            vec![
                SegmentKey::Request,
                SegmentKey::Server,
                SegmentKey::Download
            ]
        );
        assert_eq!(segments[1].width_pct, 80.0);
        assert_eq!(segments[2].width_pct, 0.0);
    }

    #[test]
    fn paused_time_is_its_own_segment() {
        // Server wait is measured from the forward time, so a 5 s request-stage pause appears
        // only as the Paused segment, never inside Server wait.
        let timings = breakdown(Some(4.0), None, 1.0, 20.0, 5.0, Some(5000.0));
        let segments = waterfall_segments(Some(&timings));
        let server = segments
            .iter()
            .find(|s| s.key == SegmentKey::Server)
            .unwrap();
        let paused = segments
            .iter()
            .find(|s| s.key == SegmentKey::Paused)
            .unwrap();
        assert_eq!(server.ms, 20.0);
        assert_eq!(paused.ms, 5000.0);
        assert_eq!(segments.last().unwrap().key, SegmentKey::Paused);
        assert_eq!(format_ms(total_ms(&segments)), "5.03 s");
    }

    #[test]
    fn empty_negative_and_non_finite_segments_are_dropped() {
        assert!(waterfall_segments(None).is_empty());
        assert!(waterfall_segments(Some(&TimingBreakdown::default())).is_empty());
        let odd = TimingBreakdown {
            connect_ms: Some(-1.0),
            tls_ms: Some(f64::NAN),
            server_ms: Some(0.0),
            ..TimingBreakdown::default()
        };
        let segments = waterfall_segments(Some(&odd));
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].key, SegmentKey::Server);
        assert_eq!(segments[0].width_pct, 0.0);
    }

    #[test]
    fn format_ms_matches_js() {
        assert_eq!(format_ms(0.0), "0.00 ms");
        assert_eq!(format_ms(12.345), "12.35 ms");
        assert_eq!(format_ms(999.994), "999.99 ms");
        assert_eq!(format_ms(1000.0), "1.00 s");
        assert_eq!(format_ms(61_234.0), "61.23 s");
    }

    #[test]
    fn gap_statistics() {
        assert_eq!(median(&[]), None);
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 3.0, 2.0]), Some(2.5));
        assert_eq!(long_gap_threshold(&[10.0, 10.0, 10.0]), f64::INFINITY);
        assert_eq!(long_gap_threshold(&[10.0, 10.0, 10.0, 50.0]), 30.0);
        assert_eq!(long_gap_threshold(&[0.0, 0.0, 0.0, 9.0]), f64::INFINITY);
        let gaps: Vec<f64> = (1..=20).map(f64::from).collect();
        let summary = gap_summary(&gaps).unwrap();
        assert_eq!(summary.count, 20);
        assert_eq!(summary.min_ms, 1.0);
        assert_eq!(summary.max_ms, 20.0);
        assert_eq!(summary.avg_ms, 10.5);
        assert_eq!(summary.p95_ms, 19.0);
        assert!(gap_summary(&[f64::NAN]).is_none());
    }

    #[test]
    fn event_gaps_fill_from_received_times() {
        let events = [
            GapInput {
                received_at: Some(10.5),
                gap_ms: None,
            },
            GapInput {
                received_at: Some(10.75),
                gap_ms: None,
            },
            GapInput {
                received_at: Some(11.0),
                gap_ms: Some(240.0),
            },
            GapInput {
                received_at: None,
                gap_ms: None,
            },
            GapInput {
                received_at: Some(11.5),
                gap_ms: None,
            },
        ];
        let gaps = event_gaps(&events, Some(10_000.0));
        assert_eq!(
            gaps,
            vec![Some(500.0), Some(250.0), Some(240.0), None, Some(500.0)]
        );
        assert_eq!(event_gaps(&events[..1], None), vec![None]);
        let missing = [
            GapInput {
                received_at: None,
                gap_ms: Some(5.0),
            },
            GapInput {
                received_at: Some(1.0),
                gap_ms: None,
            },
        ];
        let gaps = event_gaps(&missing, None);
        assert_eq!(gaps[0], Some(5.0));
        assert!(gaps[1].unwrap().is_nan());
    }
}
