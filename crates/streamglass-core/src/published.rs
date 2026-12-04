//! Lock-free view of the engine configuration that the proxy reads for every request.
//!
//! [`crate::EngineState`] publishes into this cell whenever configuration changes
//! ([`crate::EngineState::changed`] with `None`, and [`crate::EngineState::update_settings`] for
//! the pause switch), so a request reads the pause switch and the rule lists without taking the
//! global engine lock. Rules, traffic tools and scenarios are shared `Arc` snapshots that are
//! swapped on change: handing one to a request is a reference-count bump, not a deep clone.
//!
//! The cell is only a view. The engine state stays authoritative, and code that edits
//! `rules`, `traffic_tools`, `scenarios` or `settings.capture_paused` directly instead of
//! through a mutator must call [`crate::EngineState::changed`] with `None` afterwards.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use parking_lot::{Mutex, RwLock};
use tokio::sync::watch;

use crate::models::{Rule, ScenarioConfig, TrafficRulesConfig};
use crate::storage::WriteBackpressure;

const PAUSED_BIT: u64 = 1 << 63;

/// Bitmask flag on [`PublishedConfig::sse_fast_flags`] indicating at least one enabled user rule
/// targets the `"event"` stage.
pub const SSE_FLAG_HAS_EVENT_RULES: u8 = 1 << 0;
/// Bitmask flag on [`PublishedConfig::sse_fast_flags`] indicating the Network Conditioner is
/// enabled.
pub const SSE_FLAG_NETWORK_ENABLED: u8 = 1 << 1;

fn compute_sse_fast_flags(rules: &[Rule], traffic_tools: &TrafficRulesConfig) -> u8 {
    let mut flags = 0u8;
    if rules
        .iter()
        .any(|rule| rule.is_enabled() && rule.stages.iter().any(|s| s == "event"))
    {
        flags |= SSE_FLAG_HAS_EVENT_RULES;
    }
    if traffic_tools.network.enabled {
        flags |= SSE_FLAG_NETWORK_ENABLED;
    }
    flags
}

/// Immutable rules, traffic tools and scenarios as of one configuration revision.
#[derive(Debug)]
pub struct ConfigSnapshot {
    pub rules: Arc<Vec<Rule>>,
    pub traffic_tools: Arc<TrafficRulesConfig>,
    pub scenarios: Arc<Vec<ScenarioConfig>>,
    has_request_tools: bool,
}

impl ConfigSnapshot {
    fn new(
        rules: Arc<Vec<Rule>>,
        traffic_tools: Arc<TrafficRulesConfig>,
        scenarios: Arc<Vec<ScenarioConfig>>,
    ) -> Self {
        let has_request_tools = traffic_tools.map_local_rules.iter().any(|r| r.enabled)
            || scenarios.iter().any(|s| s.enabled)
            || !traffic_tools.map_remote_rules.is_empty()
            || !traffic_tools.rewrite_rules.is_empty()
            || !traffic_tools.block_rules.is_empty();
        Self {
            rules,
            traffic_tools,
            scenarios,
            has_request_tools,
        }
    }

    /// True when a Block, Map Local, Map Remote, Rewrite or scenario rule could touch a request.
    #[must_use]
    pub fn has_request_tools(&self) -> bool {
        self.has_request_tools
    }

    /// True when any rule, tool or scenario exists that could change a flow.
    #[must_use]
    pub fn may_change_flows(&self) -> bool {
        self.has_request_tools || !self.rules.is_empty()
    }

    /// True when at least one scenario is enabled.
    #[must_use]
    pub fn has_enabled_scenarios(&self) -> bool {
        self.scenarios.iter().any(|s| s.enabled)
    }
}

/// Shared handle to the published pause switch and configuration snapshot.
#[derive(Debug)]
pub struct PublishedConfig {
    /// Bit 63 is `capture_paused`; the low 63 bits are `capture_epoch`.
    pause: AtomicU64,
    /// Mirror of `settings.proxy_enabled` for lock-free readers.
    proxy_enabled: AtomicBool,
    /// Change notifier for `settings.proxy_enabled` so background followers avoid subscribing to
    /// the high-volume proxy event broadcast.
    proxy_enabled_tx: watch::Sender<bool>,
    /// Lock-free bitmask (`SSE_FLAG_*`) summarizing whether SSE event rules or network
    /// conditioning are currently enabled.
    sse_fast_flags: AtomicU8,
    /// Monotonic mirror of [`crate::EngineState::revision`] for lock-free reads.
    revision: AtomicU64,
    snapshot: RwLock<Arc<ConfigSnapshot>>,
    write_gate: WriteBackpressure,
    /// Captures whose first save is still to come ([`Self::register_unsaved`]).
    unsaved: Mutex<HashMap<String, UnsavedCapture>>,
    /// Number of entries in `unsaved`, so removals skip the map lock when there are none.
    unsaved_count: AtomicUsize,
}

#[derive(Debug)]
struct UnsavedCapture {
    effective_device: String,
    /// A removal that would have deleted this capture had it been saved already.
    removed: bool,
}

impl PublishedConfig {
    pub(crate) fn new(
        paused: bool,
        proxy_enabled: bool,
        epoch: u64,
        rules: &[Rule],
        traffic_tools: &TrafficRulesConfig,
        scenarios: &[ScenarioConfig],
        write_gate: WriteBackpressure,
    ) -> Arc<Self> {
        let (proxy_enabled_tx, _) = watch::channel(proxy_enabled);
        let sse_fast_flags = compute_sse_fast_flags(rules, traffic_tools);
        Arc::new(Self {
            pause: AtomicU64::new(Self::pack(paused, epoch)),
            proxy_enabled: AtomicBool::new(proxy_enabled),
            proxy_enabled_tx,
            sse_fast_flags: AtomicU8::new(sse_fast_flags),
            revision: AtomicU64::new(0),
            snapshot: RwLock::new(Arc::new(ConfigSnapshot::new(
                Arc::new(rules.to_vec()),
                Arc::new(traffic_tools.clone()),
                Arc::new(scenarios.to_vec()),
            ))),
            write_gate,
            unsaved: Mutex::new(HashMap::new()),
            unsaved_count: AtomicUsize::new(0),
        })
    }

    fn pack(paused: bool, epoch: u64) -> u64 {
        (epoch & !PAUSED_BIT) | if paused { PAUSED_BIT } else { 0 }
    }

    /// Current `(capture_paused, capture_epoch)` without taking the engine lock.
    #[must_use]
    pub fn pause_and_epoch(&self) -> (bool, u64) {
        let packed = self.pause.load(Ordering::Acquire);
        (packed & PAUSED_BIT != 0, packed & !PAUSED_BIT)
    }

    /// Current `settings.proxy_enabled` without taking the engine lock.
    #[must_use]
    pub fn proxy_enabled(&self) -> bool {
        self.proxy_enabled.load(Ordering::Acquire)
    }

    /// Subscribe to `settings.proxy_enabled` changes without joining the high-volume proxy event
    /// broadcast.
    #[must_use]
    pub fn subscribe_proxy_enabled(&self) -> watch::Receiver<bool> {
        self.proxy_enabled_tx.subscribe()
    }

    /// Lock-free bitmask (`SSE_FLAG_HAS_EVENT_RULES | SSE_FLAG_NETWORK_ENABLED`) for the SSE
    /// forwarding hot path (zero `RwLock::read()`, zero `Arc::clone()`).
    #[must_use]
    pub fn sse_fast_flags(&self) -> u8 {
        self.sse_fast_flags.load(Ordering::Acquire)
    }

    /// Wait out a backed-up capture write queue. Call before taking the engine lock to save a
    /// record, so a slow disk does not stall everything else that needs the lock.
    pub fn wait_for_write_capacity(&self) {
        self.write_gate.wait_for_capacity();
    }

    /// Current engine revision without taking the engine lock.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// The configuration as of the last publish, as a cheap shared handle.
    #[must_use]
    pub fn snapshot(&self) -> Arc<ConfigSnapshot> {
        Arc::clone(&self.snapshot.read())
    }

    /// Announce a capture `id` (whose [`crate::CaptureRecord::effective_device`] is
    /// `effective_device`) that exists as far as the flow is concerned but whose first save has
    /// been handed to another thread. Clears and deletes issued from now on are remembered for it,
    /// exactly as if it had already been saved and deleted. Call [`Self::settle_unsaved`] under
    /// the engine lock when the save happens.
    pub fn register_unsaved(&self, id: &str, effective_device: &str) {
        let mut unsaved = self.unsaved.lock();
        let entry = UnsavedCapture {
            effective_device: effective_device.to_string(),
            removed: false,
        };
        if unsaved.insert(id.to_string(), entry).is_none() {
            self.unsaved_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Forget the unsaved capture `id` and report whether a removal invalidated it, in which
    /// case it must not be saved. Call with the engine lock held, in the same critical section
    /// as the save, so a removal cannot slip in between.
    pub fn settle_unsaved(&self, id: &str) -> bool {
        if self.unsaved_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        match self.unsaved.lock().remove(id) {
            Some(entry) => {
                self.unsaved_count.fetch_sub(1, Ordering::AcqRel);
                entry.removed
            }
            None => false,
        }
    }

    /// Ids registered with [`Self::register_unsaved`] and not settled yet.
    #[doc(hidden)]
    #[must_use]
    pub fn unsaved_ids(&self) -> Vec<String> {
        self.unsaved.lock().keys().cloned().collect()
    }

    /// Every unsaved capture is removed (clearing all captures).
    pub(crate) fn note_all_removed(&self) {
        self.note_removed(None, None);
    }

    /// Mark unsaved captures matching a delete by `id` and/or effective `device` (`None`
    /// matches everything), the same match [`crate::EngineState::delete_records`] applies to
    /// saved captures.
    pub(crate) fn note_removed(&self, id: Option<&str>, device: Option<&str>) {
        if self.unsaved_count.load(Ordering::Acquire) == 0 {
            return;
        }
        for (entry_id, entry) in self.unsaved.lock().iter_mut() {
            if id.is_none_or(|target| entry_id == target)
                && device.is_none_or(|target| entry.effective_device == target)
            {
                entry.removed = true;
            }
        }
    }

    pub(crate) fn publish_pause(&self, paused: bool, epoch: u64) {
        self.pause
            .store(Self::pack(paused, epoch), Ordering::Release);
    }

    pub(crate) fn publish_proxy_enabled(&self, enabled: bool) {
        self.proxy_enabled.store(enabled, Ordering::Release);
        self.proxy_enabled_tx.send_if_modified(|current| {
            if *current == enabled {
                false
            } else {
                *current = enabled;
                true
            }
        });
    }

    pub(crate) fn publish_revision(&self, revision: u64) {
        self.revision.store(revision, Ordering::Release);
    }

    /// Swap in whichever of the three lists differ from the published ones. Unchanged lists keep
    /// their `Arc`, so requests holding an older snapshot keep seeing consistent data.
    pub(crate) fn publish_config(
        &self,
        rules: &[Rule],
        traffic_tools: &TrafficRulesConfig,
        scenarios: &[ScenarioConfig],
    ) {
        let current = self.snapshot();
        let rules_same = current.rules.as_slice() == rules;
        let tools_same = *current.traffic_tools == *traffic_tools;
        let scenarios_same = current.scenarios.as_slice() == scenarios;
        if rules_same && tools_same && scenarios_same {
            return;
        }
        let next = ConfigSnapshot::new(
            if rules_same {
                Arc::clone(&current.rules)
            } else {
                Arc::new(rules.to_vec())
            },
            if tools_same {
                Arc::clone(&current.traffic_tools)
            } else {
                Arc::new(traffic_tools.clone())
            },
            if scenarios_same {
                Arc::clone(&current.scenarios)
            } else {
                Arc::new(scenarios.to_vec())
            },
        );
        let flags = compute_sse_fast_flags(rules, traffic_tools);
        *self.snapshot.write() = Arc::new(next);
        self.sse_fast_flags.store(flags, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::models::{BlockRule, Rule, ScenarioConfig, SettingsUpdate};
    use crate::state::EngineState;

    fn rule(id: &str) -> Rule {
        Rule {
            id: id.to_string(),
            pattern: "*".to_string(),
            method: "*".to_string(),
            stages: vec!["request".to_string()],
            script: None,
            breakpoint: Some(true),
            enabled: Some(true),
            order: None,
            folder_id: None,
            extra: Default::default(),
        }
    }

    fn block(id: &str) -> BlockRule {
        BlockRule {
            id: id.to_string(),
            name: id.to_string(),
            enabled: true,
            method: "*".to_string(),
            pattern: "*".to_string(),
            group: None,
            action: "respond".to_string(),
            status_code: 451,
            body: None,
        }
    }

    fn pause(state: &mut EngineState, paused: bool) {
        state
            .update_settings(
                SettingsUpdate {
                    capture_paused: Some(paused),
                    ..Default::default()
                },
                false,
            )
            .unwrap();
    }

    #[test]
    fn pause_and_epoch_follow_update_settings_immediately() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let published = state.published();
        assert_eq!(published.pause_and_epoch(), (false, 0));

        pause(&mut state, true);
        assert_eq!(published.pause_and_epoch(), (true, 1));
        assert_eq!(
            (state.settings.capture_paused, state.capture_epoch),
            (true, 1)
        );

        // Resuming keeps the epoch; pausing again advances it.
        pause(&mut state, false);
        assert_eq!(published.pause_and_epoch(), (false, 1));
        pause(&mut state, true);
        assert_eq!(published.pause_and_epoch(), (true, 2));
    }

    #[test]
    fn proxy_enabled_follows_update_settings_and_changed() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let published = state.published();
        assert!(published.proxy_enabled());
        let set = |state: &mut EngineState, on: bool| {
            state
                .update_settings(
                    SettingsUpdate {
                        proxy_enabled: Some(on),
                        ..Default::default()
                    },
                    false,
                )
                .unwrap();
        };
        set(&mut state, false);
        assert!(!published.proxy_enabled());
        set(&mut state, true);
        assert!(published.proxy_enabled());
        // A direct edit becomes visible once announced.
        state.settings.proxy_enabled = false;
        assert!(published.proxy_enabled());
        state.changed(None);
        assert!(!published.proxy_enabled());
        state.settings.proxy_enabled = true;
        state.publish_proxy_enabled();
        assert!(published.proxy_enabled());
    }

    #[test]
    fn changed_publishes_edits_and_keeps_unchanged_lists_shared() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let published = state.published();
        let first = published.snapshot();
        assert!(first.rules.is_empty());
        assert!(!first.may_change_flows());

        state.rules = vec![rule("one")];
        // Not visible until the edit is announced.
        assert!(published.snapshot().rules.is_empty());
        state.changed(None);
        let second = published.snapshot();
        assert_eq!(second.rules.len(), 1);
        assert!(second.may_change_flows());
        assert!(!second.has_request_tools());
        // The tool and scenario lists did not change, so they are the same allocations.
        assert!(Arc::ptr_eq(&first.traffic_tools, &second.traffic_tools));
        assert!(Arc::ptr_eq(&first.scenarios, &second.scenarios));
        assert!(!Arc::ptr_eq(&first.rules, &second.rules));

        // An earlier snapshot is not changed by later publishes.
        state.traffic_tools.block_rules = vec![block("b")];
        state.changed(None);
        let third = published.snapshot();
        assert!(third.has_request_tools());
        assert!(Arc::ptr_eq(&second.rules, &third.rules));
        assert!(second.traffic_tools.block_rules.is_empty());
        assert_eq!(third.traffic_tools.block_rules.len(), 1);

        // Publishing with nothing changed keeps the very same snapshot.
        state.changed(None);
        assert!(Arc::ptr_eq(&third, &published.snapshot()));
    }

    #[test]
    fn unsaved_captures_are_invalidated_by_the_removals_that_would_have_deleted_them() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let published = state.published();

        // Nothing registered: settling is a no-op.
        assert!(!published.settle_unsaved("none"));

        for (id, device) in [("a", "10.0.0.1"), ("b", "10.0.0.2"), ("c", "10.0.0.1")] {
            published.register_unsaved(id, device);
        }
        assert_eq!(published.unsaved_ids().len(), 3);

        // Deleting another id, or the same id on another device, touches nothing.
        state.delete_records(Some("zzz"), None).unwrap();
        state.delete_records(Some("a"), Some("10.0.0.9")).unwrap();
        state.delete_records(None, Some("10.0.0.9")).unwrap();
        // A delete by id removes just that capture; by device, the devices' captures.
        state.delete_records(Some("a"), None).unwrap();
        state.delete_records(None, Some("10.0.0.2")).unwrap();
        assert!(published.settle_unsaved("a"));
        assert!(published.settle_unsaved("b"));
        assert!(!published.settle_unsaved("c"), "no removal matched it");
        assert!(
            published.unsaved_ids().is_empty(),
            "settling forgets the capture"
        );

        // Clearing removes every capture, saved or not.
        published.register_unsaved("d", "10.0.0.1");
        state.discard_captures().unwrap();
        assert!(published.settle_unsaved("d"));

        // So does clearing the unpinned captures at startup.
        published.register_unsaved("e", "10.0.0.1");
        state.clear_unpinned_captures().unwrap();
        assert!(published.settle_unsaved("e"));

        // A capture registered after a removal is not affected by it.
        published.register_unsaved("f", "10.0.0.1");
        assert!(!published.settle_unsaved("f"));
    }

    #[test]
    fn mutators_publish_scenarios_and_rules() {
        let mut state = EngineState::open_in_memory(47821).unwrap();
        let published = state.published();
        state
            .put_scenarios(vec![ScenarioConfig {
                id: "s".to_string(),
                name: "s".to_string(),
                pattern: "*".to_string(),
                method: "*".to_string(),
                enabled: true,
                action: "http-error-once".to_string(),
                event_count: 1,
                delay_ms: 1000,
                status_code: 503,
            }])
            .unwrap();
        assert!(published.snapshot().has_enabled_scenarios());

        let revision = state.rules_revision;
        state.put_rules(Some(revision), vec![rule("r")]).unwrap();
        assert_eq!(published.snapshot().rules[0].id, "r");
    }

    #[test]
    fn sse_fast_flags_and_proxy_enabled_watch_track_changes() {
        use super::{SSE_FLAG_HAS_EVENT_RULES, SSE_FLAG_NETWORK_ENABLED};

        let mut state = EngineState::open_in_memory(47821).unwrap();
        let published = state.published();
        assert_eq!(published.sse_fast_flags(), 0);

        let mut rx = published.subscribe_proxy_enabled();
        assert!(*rx.borrow_and_update());

        // Non-event rule does not set SSE_FLAG_HAS_EVENT_RULES.
        state.rules = vec![rule("req-only")];
        state.changed(None);
        assert_eq!(published.sse_fast_flags(), 0);

        // Disabled event rule does not set SSE_FLAG_HAS_EVENT_RULES.
        let mut disabled_ev = rule("ev-disabled");
        disabled_ev.stages = vec!["event".to_string()];
        disabled_ev.enabled = Some(false);
        state.rules.push(disabled_ev);
        state.changed(None);
        assert_eq!(published.sse_fast_flags(), 0);

        // Enabled event rule sets SSE_FLAG_HAS_EVENT_RULES.
        let mut enabled_ev = rule("ev-enabled");
        enabled_ev.stages = vec!["event".to_string()];
        state.rules.push(enabled_ev);
        state.changed(None);
        assert_eq!(published.sse_fast_flags(), SSE_FLAG_HAS_EVENT_RULES);

        // Enabling network sets SSE_FLAG_NETWORK_ENABLED alongside event rules.
        state.traffic_tools.network.enabled = true;
        state.changed(None);
        assert_eq!(
            published.sse_fast_flags(),
            SSE_FLAG_HAS_EVENT_RULES | SSE_FLAG_NETWORK_ENABLED
        );

        // Clearing both returns flags to 0.
        state.rules.clear();
        state.traffic_tools.network.enabled = false;
        state.changed(None);
        assert_eq!(published.sse_fast_flags(), 0);

        // proxy_enabled watch only notifies on transitions.
        state.settings.proxy_enabled = false;
        state.publish_proxy_enabled();
        assert!(rx.has_changed().unwrap());
        assert!(!*rx.borrow_and_update());

        // Redundant publish with same value does not mark changed.
        state.publish_proxy_enabled();
        assert!(!rx.has_changed().unwrap());

        state.settings.proxy_enabled = true;
        state.publish_proxy_enabled();
        assert!(rx.has_changed().unwrap());
        assert!(*rx.borrow_and_update());
    }
}
