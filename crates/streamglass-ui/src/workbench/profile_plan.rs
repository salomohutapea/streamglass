//! What the Profiler shows: the history of readings, the graph bars, plain-word summaries and
//! the memory hint. Pure data, so the wording and the hint rules are tested without a window.

use std::collections::VecDeque;
use std::time::Duration;

use streamglass_platform::device_control::{DeviceKind, ProfileSample};

/// How many readings the graphs keep.
pub const HISTORY: usize = 90;
const MEGABYTE: f64 = 1024. * 1024.;
/// Readings needed before a memory hint is worth giving (about a minute).
const HINT_MIN_READINGS: usize = 30;
const HINT_MIN_GROWTH: f64 = 15. * MEGABYTE;

/// The readings so far, oldest first.
#[derive(Debug, Default, Clone)]
pub struct History {
    samples: VecDeque<ProfileSample>,
}

impl History {
    pub fn push(&mut self, sample: ProfileSample) {
        if self.samples.len() == HISTORY {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    #[must_use]
    pub fn from_samples(samples: impl IntoIterator<Item = ProfileSample>) -> Self {
        let mut history = Self::default();
        for sample in samples {
            history.push(sample);
        }
        history
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    #[must_use]
    pub fn latest(&self) -> Option<ProfileSample> {
        self.samples.back().copied()
    }

    #[must_use]
    pub fn cpu(&self) -> Vec<f32> {
        self.samples.iter().map(|s| s.cpu_percent).collect()
    }

    #[must_use]
    pub fn memory(&self) -> Vec<f32> {
        self.samples.iter().map(|s| s.memory_bytes as f32).collect()
    }
}

/// Bar heights from 0 to 1 for the last `count` values, newest on the right. Missing history
/// on the left is zero so the graph fills in from the right.
#[must_use]
pub fn bars(values: &[f32], top: f32, count: usize) -> Vec<f32> {
    let top = top.max(f32::EPSILON);
    let shown = &values[values.len().saturating_sub(count)..];
    let mut out = vec![0.; count - shown.len()];
    out.extend(shown.iter().map(|v| (v / top).clamp(0., 1.)));
    out
}

/// Top of the processor graph: 100 until the app uses more than one core.
#[must_use]
pub fn cpu_top(values: &[f32]) -> f32 {
    let peak = values.iter().copied().fold(0., f32::max);
    (peak / 100.).ceil().max(1.) * 100.
}

/// Top of the memory graph: the peak plus a quarter, rounded up to 50 MB.
#[must_use]
pub fn memory_top(values: &[f32]) -> f32 {
    let peak = values.iter().copied().fold(0., f32::max) as f64;
    let step = 50. * MEGABYTE;
    ((peak * 1.25 / step).ceil().max(1.) * step) as f32
}

#[must_use]
pub fn format_memory(bytes: u64) -> String {
    let megabytes = bytes as f64 / MEGABYTE;
    if megabytes >= 1024. {
        format!("{:.1} GB", megabytes / 1024.)
    } else {
        format!("{megabytes:.0} MB")
    }
}

#[must_use]
pub fn format_cpu(percent: f32) -> String {
    format!("{}%", percent.round() as i32)
}

/// How busy the processor is, in a word.
#[must_use]
pub fn cpu_word(percent: f32) -> &'static str {
    match percent {
        p if p < 25. => "Calm",
        p if p < 60. => "Busy",
        _ => "Very busy",
    }
}

/// What the smoothness number means, shown under it.
pub const SMOOTH_NOTE: &str =
    "of pictures were drawn on time since the app started. Higher is smoother.";

/// A memory warning for steady growth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHint {
    pub title: &'static str,
    pub body: String,
}

/// Memory that climbs steadily and never comes back down is the sign of an app that keeps
/// things it no longer needs. A single bump, or growth that later drops, is normal.
#[must_use]
pub fn memory_hint(history: &History, every: Duration) -> Option<MemoryHint> {
    let values: Vec<f64> = history
        .samples
        .iter()
        .map(|s| s.memory_bytes as f64)
        .collect();
    if values.len() < HINT_MIN_READINGS {
        return None;
    }
    let third = values.len() / 3;
    let mean = |part: &[f64]| part.iter().sum::<f64>() / part.len() as f64;
    let early = mean(&values[..third]);
    let late = mean(&values[values.len() - third..]);
    let growth = late - early;
    let rises = values.windows(2).filter(|w| w[1] >= w[0]).count();
    let steady = rises as f64 / (values.len() - 1) as f64 >= 0.7;
    let peak_then_drop = values.iter().copied().fold(0., f64::max)
        - values.last().copied().unwrap_or(0.)
        > growth * 0.5;
    if growth < HINT_MIN_GROWTH || growth < early * 0.1 || !steady || peak_then_drop {
        return None;
    }
    let seconds = every.as_secs_f64() * values.len() as f64;
    Some(MemoryHint {
        title: "Memory keeps growing",
        body: format!(
            "Memory went up by about {} in the last {} and has not come down. If you were not opening anything new, the app may be keeping memory it no longer needs. Go back to the first screen and see if it drops.",
            format_memory(growth as u64),
            minutes_word(seconds),
        ),
    })
}

fn minutes_word(seconds: f64) -> String {
    if seconds < 90. {
        format!("{} seconds", seconds.round() as u32)
    } else {
        format!("{} minutes", (seconds / 60.).round() as u32)
    }
}

/// Memory at the moment the person pressed Take memory snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub bytes: u64,
}

/// How memory has moved since the snapshot, in a sentence.
#[must_use]
pub fn since_snapshot(snapshot: Snapshot, now: u64) -> String {
    let (word, diff) = if now >= snapshot.bytes {
        ("more", now - snapshot.bytes)
    } else {
        ("less", snapshot.bytes - now)
    };
    if (diff as f64) < MEGABYTE {
        "About the same as at the snapshot.".into()
    } else {
        format!("{} {word} than at the snapshot.", format_memory(diff))
    }
}

/// Seconds between readings: the simulator takes about a second to answer, so it is read less
/// often than the emulator.
#[must_use]
pub fn read_every(kind: DeviceKind) -> Duration {
    match kind {
        DeviceKind::IosSimulator => Duration::from_secs(2),
        DeviceKind::AndroidEmulator | DeviceKind::AndroidDevice => Duration::from_secs(1),
    }
}

/// What the status chip says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileStatus {
    Starting,
    Live,
    Trouble(String),
}

impl ProfileStatus {
    #[must_use]
    pub fn of(has_reading: bool, failures: u32, last_error: Option<&str>) -> Self {
        match (has_reading, failures, last_error) {
            (_, n, Some(reason)) if n >= 2 => {
                Self::Trouble(super::plain_words::plain_error(reason))
            }
            (true, _, _) => Self::Live,
            _ => Self::Starting,
        }
    }

    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Starting => "Connecting",
            Self::Live => "Live",
            Self::Trouble(_) => "Can't read the app",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(cpu: f32, megabytes: f64) -> ProfileSample {
        ProfileSample {
            cpu_percent: cpu,
            memory_bytes: (megabytes * MEGABYTE) as u64,
            smooth_percent: None,
        }
    }

    fn history(values: impl IntoIterator<Item = f64>) -> History {
        let mut h = History::default();
        for v in values {
            h.push(sample(1., v));
        }
        h
    }

    #[test]
    fn history_keeps_only_the_newest_readings() {
        let mut h = History::default();
        for i in 0..(HISTORY + 10) {
            h.push(sample(i as f32, 100.));
        }
        assert_eq!(h.len(), HISTORY);
        assert_eq!(h.cpu()[0], 10.);
        assert_eq!(h.latest().unwrap().cpu_percent, (HISTORY + 9) as f32);
    }

    #[test]
    fn bars_fill_in_from_the_right_and_stay_in_range() {
        assert_eq!(bars(&[50.], 100., 3), [0., 0., 0.5]);
        assert_eq!(bars(&[10., 200.], 100., 2), [0.1, 1.]);
        assert_eq!(bars(&[1., 2., 3., 4.], 4., 2), [0.75, 1.]);
        assert_eq!(bars(&[], 100., 2), [0., 0.]);
    }

    #[test]
    fn graph_tops_leave_headroom() {
        assert_eq!(cpu_top(&[10., 40.]), 100.);
        assert_eq!(cpu_top(&[150.]), 200.);
        let mb = MEGABYTE as f32;
        assert_eq!(memory_top(&[100. * mb]), 150. * mb);
        assert_eq!(memory_top(&[]), 50. * mb);
    }

    #[test]
    fn numbers_read_in_everyday_units() {
        assert_eq!(format_memory(182 * 1024 * 1024), "182 MB");
        assert_eq!(format_memory(1536 * 1024 * 1024), "1.5 GB");
        assert_eq!(format_cpu(3.4), "3%");
        assert_eq!(cpu_word(5.), "Calm");
        assert_eq!(cpu_word(40.), "Busy");
        assert_eq!(cpu_word(90.), "Very busy");
        assert!(SMOOTH_NOTE.contains("on time"));
    }

    #[test]
    fn steady_growth_gets_a_hint_with_a_next_step() {
        let h = history((0..40).map(|i| 100. + f64::from(i) * 2.));
        let hint = memory_hint(&h, Duration::from_secs(3)).unwrap();
        assert_eq!(hint.title, "Memory keeps growing");
        assert!(hint.body.contains("MB"));
        assert!(hint.body.contains("minute"));
        assert!(hint.body.contains("Go back"));
    }

    #[test]
    fn flat_short_or_dropping_memory_gets_no_hint() {
        assert!(memory_hint(&history((0..40).map(|_| 120.)), Duration::from_secs(1)).is_none());
        assert!(
            memory_hint(
                &history((0..10).map(|i| 100. + f64::from(i) * 5.)),
                Duration::from_secs(1)
            )
            .is_none()
        );
        let up_then_down = (0..40).map(|i| {
            if i < 20 {
                100. + f64::from(i) * 4.
            } else {
                180. - f64::from(i - 20) * 4.
            }
        });
        assert!(memory_hint(&history(up_then_down), Duration::from_secs(1)).is_none());
        let small = (0..40).map(|i| 100. + f64::from(i) * 0.1);
        assert!(memory_hint(&history(small), Duration::from_secs(1)).is_none());
    }

    #[test]
    fn a_snapshot_says_how_memory_moved() {
        let snap = Snapshot {
            bytes: 100 * 1024 * 1024,
        };
        assert_eq!(
            since_snapshot(snap, 112 * 1024 * 1024),
            "12 MB more than at the snapshot."
        );
        assert_eq!(
            since_snapshot(snap, 90 * 1024 * 1024),
            "10 MB less than at the snapshot."
        );
        assert_eq!(
            since_snapshot(snap, 100 * 1024 * 1024 + 1000),
            "About the same as at the snapshot."
        );
    }

    #[test]
    fn the_simulator_is_read_less_often() {
        assert!(read_every(DeviceKind::IosSimulator) > read_every(DeviceKind::AndroidEmulator));
    }

    #[test]
    fn status_turns_to_trouble_after_repeated_failures_with_a_plain_reason() {
        assert_eq!(ProfileStatus::of(false, 0, None), ProfileStatus::Starting);
        assert_eq!(ProfileStatus::of(true, 1, Some("x")), ProfileStatus::Live);
        let ProfileStatus::Trouble(reason) =
            ProfileStatus::of(true, 2, Some("device unauthorized"))
        else {
            panic!("expected trouble");
        };
        assert!(reason.contains("trust this computer"));
        assert_eq!(ProfileStatus::Live.label(), "Live");
    }
}
