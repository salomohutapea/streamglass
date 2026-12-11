//! A short history of device actions for the Activity section.

use std::collections::VecDeque;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

pub const ACTIVITY_CAPACITY: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivityEntry {
    pub seq: u64,
    pub at: DateTime<Utc>,
    pub device_id: String,
    pub action: String,
    pub bundle_id: Option<String>,
    pub ok: bool,
    pub message: String,
    pub file: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub struct ActivityLog {
    entries: Mutex<(u64, VecDeque<ActivityEntry>)>,
}

impl ActivityLog {
    pub fn record(&self, mut entry: ActivityEntry) {
        let mut guard = self.entries.lock();
        guard.0 += 1;
        entry.seq = guard.0;
        if guard.1.len() >= ACTIVITY_CAPACITY {
            guard.1.pop_front();
        }
        guard.1.push_back(entry);
    }

    /// Newest first, optionally for one device.
    #[must_use]
    pub fn recent(&self, device_id: Option<&str>, limit: usize) -> Vec<ActivityEntry> {
        self.entries
            .lock()
            .1
            .iter()
            .rev()
            .filter(|e| device_id.is_none_or(|id| e.device_id == id))
            .take(limit)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(device: &str) -> ActivityEntry {
        ActivityEntry {
            seq: 0,
            at: Utc::now(),
            device_id: device.into(),
            action: "Screenshot".into(),
            bundle_id: None,
            ok: true,
            message: "Saved".into(),
            file: None,
        }
    }

    #[test]
    fn keeps_newest_first_and_filters_by_device() {
        let log = ActivityLog::default();
        log.record(entry("a"));
        log.record(entry("b"));
        log.record(entry("a"));
        let a = log.recent(Some("a"), 10);
        assert_eq!(a.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![3, 1]);
        assert_eq!(log.recent(None, 1)[0].seq, 3);
        for _ in 0..ACTIVITY_CAPACITY {
            log.record(entry("c"));
        }
        assert!(log.recent(Some("a"), 10).is_empty());
    }
}
