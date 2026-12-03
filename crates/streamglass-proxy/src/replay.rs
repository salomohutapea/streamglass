//! Single request replay and sequential batch Repeat runner with progress tracking
//! and isolated per-job cancellation (`backend/lab.py:113-169`, `backend/repeat_replay.py`).

use std::collections::{HashMap, VecDeque};
use std::fmt::{self, Formatter};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use streamglass_core::{CoreError, ValidatedReplayRequest, scenarios, storage};
use tokio::sync::{Notify, broadcast};
use tokio::time;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::SharedProxyState;
use crate::events::ProxyEvent;

const MAX_JOBS_RETAINED: usize = 20;

/// Single-request replay payload accepted by `POST /api/replay` and repeat jobs.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplayRequestInput {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body_base64: String,
}

/// Configuration for starting a sequential batch repeat job (`POST /api/replay-jobs`).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StartRepeatJobRequest {
    pub request: ReplayRequestInput,
    pub count: usize,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub stop_on_error: bool,
    pub confirm_send: bool,
}

/// Outcome recorded for a single iteration inside a [`ReplayJob`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReplayIterationResult {
    pub iteration: usize,
    pub record_id: String,
    pub status_code: Option<u16>,
    pub duration_ms: u64,
    pub error: Option<String>,
    pub event_count: u64,
}

/// Progress and summary snapshot for a sequential repeat replay job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReplayJob {
    pub id: String,
    pub state: String,
    pub started_at: f64,
    pub ended_at: Option<f64>,
    pub url: String,
    pub method: String,
    pub count: usize,
    pub interval_ms: u64,
    pub timeout_ms: u64,
    pub stop_on_error: bool,
    pub results: Vec<ReplayIterationResult>,
    pub error: Option<String>,
}

/// Callback interface implemented by `ProxyInner` to dispatch synthetic replay flows
/// through the exact live proxy pipeline.
pub trait ReplayDispatcher: Send + Sync {
    /// Return whether the proxy runtime is currently running.
    fn is_proxy_running(&self) -> bool;
    /// Dispatch a validated replay request through the proxy pipeline.
    fn dispatch_replay_flow(
        &self,
        flow_id: String,
        req: ValidatedReplayRequest,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = Result<Option<u16>, String>> + Send>>;
    /// Cancel an active flow and mark its capture record as an error.
    fn cancel_flow(&self, flow_id: &str, reason: &str);
    /// Flush any queued write-behind persistence operations.
    fn flush_writes(&self) -> Pin<Box<dyn Future<Output = ()> + Send>>;
}

struct JobEntry {
    job: ReplayJob,
    cancel: CancellationToken,
    done_notify: Arc<Notify>,
}

#[derive(Default)]
struct ReplayJobsState {
    jobs: HashMap<String, JobEntry>,
    order: VecDeque<String>,
}

/// Coordinates single request replays and sequential batch repeat jobs.
pub struct ReplayManager {
    state: SharedProxyState,
    events_tx: broadcast::Sender<ProxyEvent>,
    jobs_state: Mutex<ReplayJobsState>,
}

impl fmt::Debug for ReplayManager {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReplayManager")
            .field("job_count", &self.jobs_state.lock().jobs.len())
            .finish()
    }
}

impl ReplayManager {
    /// Create a new replay manager bound to shared engine state and broadcast events.
    #[must_use]
    pub fn new(state: SharedProxyState, events_tx: broadcast::Sender<ProxyEvent>) -> Self {
        Self {
            state,
            events_tx,
            jobs_state: Mutex::new(ReplayJobsState::default()),
        }
    }

    /// Validate repeat replay bounds, confirmation flag, and inner HTTP request fields.
    pub fn validate_repeat_request(
        req: &StartRepeatJobRequest,
    ) -> Result<ValidatedReplayRequest, CoreError> {
        if !(1..=100).contains(&req.count) {
            return Err(CoreError::Validation("count must be 1..100".to_string()));
        }
        if req.interval_ms > 60_000 {
            return Err(CoreError::Validation(
                "intervalMs must be 0..60000".to_string(),
            ));
        }
        if !(1_000..=60_000).contains(&req.timeout_ms) {
            return Err(CoreError::Validation(
                "timeoutMs must be 1000..60000".to_string(),
            ));
        }
        if !req.confirm_send {
            return Err(CoreError::Validation(
                "Repeated sending requires explicit confirmation".to_string(),
            ));
        }
        scenarios::validate_replay_message(
            &req.request.url,
            &req.request.method,
            &req.request.headers,
            &req.request.body_base64,
        )
    }

    /// Execute a single replay request asynchronously (`POST /api/replay`),
    /// returning its `flow_id`.
    pub fn replay_single(
        &self,
        dispatcher: Arc<dyn ReplayDispatcher>,
        input: ReplayRequestInput,
    ) -> Result<String, CoreError> {
        if !dispatcher.is_proxy_running() {
            return Err(CoreError::Validation(
                "Start the proxy before sending a request".to_string(),
            ));
        }
        let validated = scenarios::validate_replay_message(
            &input.url,
            &input.method,
            &input.headers,
            &input.body_base64,
        )?;
        let flow_id = Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let id_clone = flow_id.clone();
        tokio::spawn(async move {
            let _ = dispatcher
                .dispatch_replay_flow(id_clone, validated, cancel)
                .await;
            dispatcher.flush_writes().await;
        });
        Ok(flow_id)
    }

    /// Start a sequential repeat replay job (`POST /api/replay-jobs`).
    pub fn start_repeat_job(
        self: &Arc<Self>,
        dispatcher: Arc<dyn ReplayDispatcher>,
        req: StartRepeatJobRequest,
    ) -> Result<ReplayJob, CoreError> {
        if !dispatcher.is_proxy_running() {
            return Err(CoreError::Validation(
                "Start the proxy before sending repeated requests".to_string(),
            ));
        }
        let validated = Self::validate_repeat_request(&req)?;

        let job = {
            let mut guard = self.jobs_state.lock();
            if guard
                .jobs
                .values()
                .any(|entry| entry.job.state == "running")
            {
                return Err(CoreError::Conflict {
                    code: "conflict".to_string(),
                    message:
                        "A repeated replay is already running. Cancel it or wait for completion."
                            .to_string(),
                });
            }

            while guard.order.len() >= MAX_JOBS_RETAINED {
                if let Some(old_id) = guard.order.pop_front() {
                    guard.jobs.remove(&old_id);
                }
            }

            let job_id = Uuid::new_v4().to_string();
            let job = ReplayJob {
                id: job_id.clone(),
                state: "running".to_string(),
                started_at: storage::now_epoch_secs(),
                ended_at: None,
                url: validated.url.clone(),
                method: validated.method.clone(),
                count: req.count,
                interval_ms: req.interval_ms,
                timeout_ms: req.timeout_ms,
                stop_on_error: req.stop_on_error,
                results: Vec::new(),
                error: None,
            };
            let cancel = CancellationToken::new();
            let done_notify = Arc::new(Notify::new());
            guard.jobs.insert(
                job_id.clone(),
                JobEntry {
                    job: job.clone(),
                    cancel: cancel.clone(),
                    done_notify: Arc::clone(&done_notify),
                },
            );
            guard.order.push_back(job_id.clone());

            {
                let mut st = self.state.lock();
                st.replay_running = true;
                st.changed(None);
            }
            let _ = self.events_tx.send(ProxyEvent::ReplayJobUpdated {
                job_id: job.id.clone(),
                state: job.state.clone(),
            });

            let mgr = Arc::clone(self);
            tokio::spawn(async move {
                mgr.run_repeat_job(job_id, dispatcher, validated, cancel, done_notify)
                    .await;
            });

            job
        };

        Ok(job)
    }

    async fn run_repeat_job(
        self: Arc<Self>,
        job_id: String,
        dispatcher: Arc<dyn ReplayDispatcher>,
        validated: ValidatedReplayRequest,
        job_cancel: CancellationToken,
        done_notify: Arc<Notify>,
    ) {
        let (count, interval_ms, timeout_ms, stop_on_error) = {
            let guard = self.jobs_state.lock();
            match guard.jobs.get(&job_id) {
                Some(entry) => (
                    entry.job.count,
                    entry.job.interval_ms,
                    entry.job.timeout_ms,
                    entry.job.stop_on_error,
                ),
                None => return,
            }
        };

        let mut final_state = "complete".to_string();
        let mut final_error: Option<String> = None;

        for index in 0..count {
            if job_cancel.is_cancelled() {
                final_state = "cancelled".to_string();
                break;
            }
            if !dispatcher.is_proxy_running() || !self.state.lock().settings.proxy_enabled {
                final_state = "error".to_string();
                final_error = Some("Proxy stopped; no further requests were sent".to_string());
                break;
            }
            if index > 0 && interval_ms > 0 {
                tokio::select! {
                    _ = time::sleep(Duration::from_millis(interval_ms)) => {}
                    _ = job_cancel.cancelled() => {
                        final_state = "cancelled".to_string();
                        break;
                    }
                }
            }
            if !dispatcher.is_proxy_running() {
                final_state = "error".to_string();
                final_error = Some("Proxy stopped; no further requests were sent".to_string());
                break;
            }

            let flow_id = Uuid::new_v4().to_string();
            let flow_cancel = job_cancel.child_token();
            let started = Instant::now();

            let dispatch_fut = dispatcher.dispatch_replay_flow(
                flow_id.clone(),
                validated.clone(),
                flow_cancel.clone(),
            );
            let timeout_dur = Duration::from_millis(timeout_ms);

            let (timed_out, cancelled, dispatch_res) = tokio::select! {
                _ = job_cancel.cancelled() => {
                    flow_cancel.cancel();
                    dispatcher.cancel_flow(&flow_id, "Repeated replay cancelled");
                    (false, true, Err("Repeated replay cancelled".to_string()))
                }
                res = time::timeout(timeout_dur, dispatch_fut) => {
                    match res {
                        Ok(inner) => (false, false, inner),
                        Err(_) => {
                            flow_cancel.cancel();
                            dispatcher.cancel_flow(&flow_id, "Replay timed out");
                            (true, false, Err("Replay timed out".to_string()))
                        }
                    }
                }
            };

            dispatcher.flush_writes().await;

            if cancelled {
                final_state = "cancelled".to_string();
                break;
            }

            let duration_ms = started.elapsed().as_millis() as u64;
            let (rec_status, rec_err, event_count) = {
                let guard = self.state.lock();
                match guard.records.get(&flow_id) {
                    Some(rec) => (rec.status_code, rec.error.clone(), rec.event_count),
                    None => (None, None, 0),
                }
            };

            let (status_code, issue) = if timed_out {
                (rec_status, Some("Replay timed out".to_string()))
            } else {
                match dispatch_res {
                    Ok(code) => (code.or(rec_status), rec_err),
                    Err(err_msg) => (rec_status, rec_err.or(Some(err_msg))),
                }
            };

            let iter_result = ReplayIterationResult {
                iteration: index + 1,
                record_id: flow_id,
                status_code,
                duration_ms,
                error: issue.clone(),
                event_count,
            };

            {
                let mut guard = self.jobs_state.lock();
                if let Some(entry) = guard.jobs.get_mut(&job_id) {
                    entry.job.results.push(iter_result);
                }
            }
            let _ = self.events_tx.send(ProxyEvent::ReplayJobUpdated {
                job_id: job_id.clone(),
                state: "running".to_string(),
            });

            if stop_on_error && (issue.is_some() || status_code.is_some_and(|c| c >= 400)) {
                final_state = "stopped".to_string();
                final_error = issue.or_else(|| status_code.map(|c| format!("HTTP {c}")));
                break;
            }
        }

        let ended_at = storage::now_epoch_secs();
        {
            let mut guard = self.jobs_state.lock();
            if let Some(entry) = guard.jobs.get_mut(&job_id) {
                if entry.job.state == "running" {
                    entry.job.state = final_state.clone();
                } else {
                    final_state = entry.job.state.clone();
                }
                if entry.job.error.is_none() {
                    entry.job.error = final_error;
                }
                entry.job.ended_at = Some(ended_at);
            }
        }
        {
            let mut st = self.state.lock();
            st.replay_running = false;
            st.changed(None);
        }
        let _ = self.events_tx.send(ProxyEvent::ReplayJobUpdated {
            job_id,
            state: final_state,
        });
        let rev = self.state.lock().revision;
        let _ = self
            .events_tx
            .send(ProxyEvent::StateChanged { revision: rev });
        done_notify.notify_waiters();
    }

    /// Cancel a running repeat job by ID and wait for it to settle
    /// (`POST /api/replay-jobs/{job}/cancel`).
    pub async fn cancel_job(&self, job_id: &str) -> Result<ReplayJob, CoreError> {
        let (cancel, notify, was_running) = {
            let mut guard = self.jobs_state.lock();
            let Some(entry) = guard.jobs.get_mut(job_id) else {
                return Err(CoreError::NotFound("Not Found".to_string()));
            };
            let was_running = entry.job.state == "running";
            if was_running {
                entry.job.state = "cancelled".to_string();
            }
            (
                entry.cancel.clone(),
                Arc::clone(&entry.done_notify),
                was_running,
            )
        };

        if was_running {
            let notified = notify.notified();
            cancel.cancel();
            let _ = time::timeout(Duration::from_secs(5), notified).await;
        }

        self.jobs_state
            .lock()
            .jobs
            .get(job_id)
            .map(|e| e.job.clone())
            .ok_or_else(|| CoreError::NotFound("Not Found".to_string()))
    }

    /// Stop all running repeat jobs during proxy shutdown (`repeat_replay.py:25-33`).
    pub async fn stop_all_jobs(&self, reason: &str) {
        let running: Vec<(CancellationToken, Arc<Notify>)> = {
            let mut guard = self.jobs_state.lock();
            let mut out = Vec::new();
            for entry in guard.jobs.values_mut() {
                if entry.job.state == "running" {
                    entry.job.state = "cancelled".to_string();
                    entry.job.error = Some(reason.to_string());
                    out.push((entry.cancel.clone(), Arc::clone(&entry.done_notify)));
                }
            }
            out
        };

        for (cancel, notify) in running {
            let notified = notify.notified();
            cancel.cancel();
            let _ = time::timeout(Duration::from_secs(5), notified).await;
        }
    }

    /// Look up the latest status snapshot for `job_id`.
    #[must_use]
    pub fn job_status(&self, job_id: &str) -> Option<ReplayJob> {
        self.jobs_state
            .lock()
            .jobs
            .get(job_id)
            .map(|e| e.job.clone())
    }

    /// Return retained repeat replay jobs ordered newest first.
    #[must_use]
    pub fn list_jobs(&self) -> Vec<ReplayJob> {
        let guard = self.jobs_state.lock();
        guard
            .order
            .iter()
            .rev()
            .filter_map(|id| guard.jobs.get(id).map(|e| e.job.clone()))
            .collect()
    }
}
