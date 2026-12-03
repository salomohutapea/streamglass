//! 1-to-1 port of `backend/timings.py`: per-request timing breakdown (excluding breakpoint pauses
//! from server/request/download durations) and running SSE inter-event gap statistics.

use std::collections::VecDeque;

use crate::models::{GapStatsSnapshot, TimingBreakdown};

pub const DEFAULT_GAP_LIMIT: usize = 10_000;

/// Accumulated breakpoint pause durations for a single flow in milliseconds (`timings.py:11-15`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PauseAccumulator {
    pub request_ms: f64,
    pub response_ms: f64,
}

impl PauseAccumulator {
    /// Accumulate a breakpoint pause duration given epoch-second start and end timestamps.
    pub fn note_pause(&mut self, stage: &str, started_secs: f64, ended_secs: f64) {
        let delta_ms = (ended_secs - started_secs).max(0.0) * 1000.0;
        if stage == "request" {
            self.request_ms += delta_ms;
        } else {
            self.response_ms += delta_ms;
        }
    }

    pub fn total_ms(&self) -> f64 {
        self.request_ms + self.response_ms
    }
}

/// Epoch-second timestamps and accumulated pause durations for [`compute_timings`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TimingInput {
    pub request_start_s: Option<f64>,
    pub connect_start_s: Option<f64>,
    pub tcp_setup_s: Option<f64>,
    pub tls_setup_s: Option<f64>,
    pub forwarded_at_s: Option<f64>,
    pub response_headers_s: Option<f64>,
    pub response_end_s: Option<f64>,
    pub paused_request_ms: f64,
    pub paused_response_ms: f64,
}

fn to_ms(seconds: Option<f64>) -> Option<f64> {
    seconds.and_then(|s| {
        if s.is_finite() && s > 0.0 {
            Some(s * 1000.0)
        } else {
            None
        }
    })
}

fn span_ms(start: Option<f64>, end: Option<f64>) -> Option<f64> {
    match (start, end) {
        (Some(s), Some(e)) => Some((e - s).max(0.0)),
        _ => None,
    }
}

/// Compute epoch-millisecond timestamps and derived durations (`timings.py:17-47`).
///
/// Breakpoint pause time is reported in `pausedMs` and excluded from `serverMs`, `requestMs`,
/// and `downloadMs`. Missing values are omitted (`None`).
pub fn compute_timings(input: &TimingInput) -> TimingBreakdown {
    let request_start = to_ms(input.request_start_s);
    let connect_start = to_ms(input.connect_start_s);
    let tcp_setup = to_ms(input.tcp_setup_s);
    let tls_setup = to_ms(input.tls_setup_s);
    let forwarded_at = to_ms(input.forwarded_at_s);
    let handshake_done = tls_setup.or(tcp_setup);
    let request_sent = match (forwarded_at, handshake_done) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let response_headers = to_ms(input.response_headers_s);
    let response_end = to_ms(input.response_end_s);

    let connect_ms = span_ms(connect_start, tcp_setup);
    let tls_ms = span_ms(tcp_setup, tls_setup);
    let server_ms = span_ms(request_sent, response_headers);

    let before_send = span_ms(request_start, request_sent);
    let request_ms = before_send.map(|total| {
        (total - connect_ms.unwrap_or(0.0) - tls_ms.unwrap_or(0.0) - input.paused_request_ms)
            .max(0.0)
    });

    let download_raw = span_ms(response_headers, response_end);
    let download_ms = download_raw.map(|d| (d - input.paused_response_ms).max(0.0));

    let total_paused = input.paused_request_ms + input.paused_response_ms;
    let paused_ms = if total_paused > 0.0 {
        Some(total_paused)
    } else {
        None
    };

    TimingBreakdown {
        request_start,
        connect_start,
        tcp_setup,
        tls_setup,
        request_sent,
        response_headers,
        response_end,
        connect_ms,
        tls_ms,
        server_ms,
        request_ms,
        download_ms,
        paused_ms,
    }
}

/// Running inter-event gap statistics over the newest `limit` gaps (`timings.py:49-65`).
#[derive(Debug, Clone)]
pub struct RunningGapStats {
    limit: usize,
    order: VecDeque<f64>,
    sorted: Vec<f64>,
    total: f64,
}

impl Default for RunningGapStats {
    fn default() -> Self {
        Self::new(DEFAULT_GAP_LIMIT)
    }
}

impl RunningGapStats {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            order: VecDeque::new(),
            sorted: Vec::new(),
            total: 0.0,
        }
    }

    pub fn add(&mut self, gap: f64) -> GapStatsSnapshot {
        self.order.push_back(gap);
        let ins_pos = self
            .sorted
            .binary_search_by(|probe| probe.total_cmp(&gap))
            .unwrap_or_else(|e| e);
        self.sorted.insert(ins_pos, gap);
        self.total += gap;

        if self.order.len() > self.limit
            && let Some(oldest) = self.order.pop_front()
        {
            if let Ok(rem_pos) = self
                .sorted
                .binary_search_by(|probe| probe.total_cmp(&oldest))
            {
                self.sorted.remove(rem_pos);
            }
            self.total -= oldest;
        }

        snapshot_from_sorted(&self.sorted, self.total)
    }
}

/// Compute min/avg/p95/max (nearest-rank p95) over inter-event gaps in ms (`timings.py:67-73`).
pub fn gap_stats(gaps: &[f64]) -> Option<GapStatsSnapshot> {
    if gaps.is_empty() {
        return None;
    }
    let mut sorted = gaps.to_vec();
    sorted.sort_by(f64::total_cmp);
    let total: f64 = sorted.iter().sum();
    Some(snapshot_from_sorted(&sorted, total))
}

fn snapshot_from_sorted(sorted: &[f64], total: f64) -> GapStatsSnapshot {
    let count = sorted.len();
    let p95_idx = ((0.95 * count as f64).ceil() as usize).saturating_sub(1);
    GapStatsSnapshot {
        count,
        min_ms: sorted[0],
        avg_ms: total / count as f64,
        p95_ms: sorted[p95_idx.min(count - 1)],
        max_ms: sorted[count - 1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: Option<f64>, b: f64) {
        let val = a.expect("expected Some(f64)");
        assert!((val - b).abs() < 1e-6, "expected {b}, got {val}");
    }

    #[test]
    fn breakdown_from_epoch_seconds_and_handshake_wait() {
        let input = TimingInput {
            request_start_s: Some(100.0),
            connect_start_s: Some(100.02),
            tcp_setup_s: Some(100.07),
            tls_setup_s: Some(100.15),
            forwarded_at_s: Some(100.05),
            response_headers_s: Some(100.9),
            response_end_s: Some(101.4),
            paused_request_ms: 0.0,
            paused_response_ms: 0.0,
        };
        let t = compute_timings(&input);
        approx_eq(t.request_start, 100_000.0);
        approx_eq(t.connect_ms, 50.0);
        approx_eq(t.tls_ms, 80.0);
        approx_eq(t.request_sent, 100_150.0);
        approx_eq(t.server_ms, 750.0);
        approx_eq(t.request_ms, 20.0);
        approx_eq(t.download_ms, 500.0);
        assert!(t.paused_ms.is_none());
    }

    #[test]
    fn breakpoint_time_is_excluded_from_server_and_download_time() {
        let mut pauses = PauseAccumulator::default();
        pauses.note_pause("request", 10.0, 70.0);
        pauses.note_pause("response", 20.0, 20.1);
        let input = TimingInput {
            request_start_s: Some(100.0),
            connect_start_s: Some(100.02),
            tcp_setup_s: Some(100.07),
            tls_setup_s: None,
            forwarded_at_s: Some(130.0),
            response_headers_s: Some(130.4),
            response_end_s: Some(130.9),
            paused_request_ms: pauses.request_ms,
            paused_response_ms: pauses.response_ms,
        };
        let t = compute_timings(&input);
        approx_eq(t.server_ms, 400.0);
        approx_eq(t.download_ms, 400.0);
        approx_eq(t.paused_ms, 60_100.0);
    }

    #[test]
    fn missing_values_omitted_and_reused_connection_has_no_handshake() {
        let empty = compute_timings(&TimingInput::default());
        assert_eq!(empty, TimingBreakdown::default());

        let reused = compute_timings(&TimingInput {
            request_start_s: Some(100.0),
            forwarded_at_s: Some(100.02),
            response_headers_s: Some(100.9),
            response_end_s: Some(101.4),
            ..Default::default()
        });
        assert!(reused.connect_ms.is_none());
        assert!(reused.tls_ms.is_none());
        approx_eq(reused.server_ms, 880.0);
    }

    #[test]
    fn gap_stats_and_running_window_parity() {
        assert!(gap_stats(&[]).is_none());
        let mut gaps = vec![100.0; 18];
        gaps.push(10.0);
        gaps.push(1000.0);
        let s = gap_stats(&gaps).unwrap();
        assert_eq!(s.count, 20);
        assert_eq!(s.min_ms, 10.0);
        assert_eq!(s.max_ms, 1000.0);
        assert_eq!(s.p95_ms, 100.0);
        assert!((s.avg_ms - 140.5).abs() < 1e-6);

        let mut running = RunningGapStats::new(3);
        running.add(500.0);
        running.add(10.0);
        running.add(20.0);
        let latest = running.add(30.0); // evicts 500.0 -> [10, 20, 30]
        assert_eq!(latest.count, 3);
        assert_eq!(latest.min_ms, 10.0);
        assert_eq!(latest.max_ms, 30.0);
        assert!((latest.avg_ms - 20.0).abs() < 1e-6);
    }
}
