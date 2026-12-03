//! Wireless-debugging ADB QR pairing over mDNS (`adb-pairing.mjs` 1-to-1 port).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;

use crate::runner::{self, CommandRunner, PlatformError};

static ADDRESS_PORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9.\[\]:-]+:\d+$").expect("valid mdns address regex"));
static TRAILING_PORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":\d+$").expect("valid trailing port regex"));
static PAIRED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Successfully paired").expect("valid paired regex"));
static CONNECTED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)connected to").expect("valid connected regex"));

/// Discovered mDNS ADB pairing or connection endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MdnsService {
    pub name: String,
    pub address: String,
}

/// Parse `adb mdns services` output, filtering by service type, optional instance name, and safe
/// `host:port` endpoints.
#[must_use]
pub fn parse_mdns(text: &str, service_type: &str, name: Option<&str>) -> Vec<MdnsService> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.trim().split_whitespace().collect();
            if fields.len() != 3 || !fields[1].contains(service_type) {
                return None;
            }
            if let Some(expected) = name
                && !expected.is_empty()
                && fields[0] != expected
                && fields[0] != format!("{expected}.{service_type}.")
            {
                return None;
            }
            if !ADDRESS_PORT_RE.is_match(fields[2]) {
                return None;
            }
            Some(MdnsService {
                name: fields[0].to_string(),
                address: fields[2].to_string(),
            })
        })
        .collect()
}

/// Lifecycle state of an active or completed wireless ADB pairing session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum PairingState {
    Waiting { name: String },
    Paired { name: String },
    Connected { name: String },
    Error { message: String },
    Cancelled,
}

/// Metadata returned when starting a new QR pairing session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingStartResult {
    pub name: String,
    pub qr_text: String,
}

#[derive(Debug, Clone)]
struct ActiveSession {
    id: u64,
    name: String,
    password: String,
    started_ms: i64,
    paired: bool,
    host: Option<String>,
}

/// Boxed future resolving to the host `adb` binary path if installed.
pub type AdbPathFuture<'a> = Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;

struct PairingInner {
    session: Option<ActiveSession>,
    next_id: u64,
    busy: bool,
    timer: Option<JoinHandle<()>>,
}

struct AdbPairingCore {
    inner: Mutex<PairingInner>,
    runner: Arc<dyn CommandRunner>,
    adb_path: Arc<dyn Fn() -> AdbPathFuture<'static> + Send + Sync>,
    changed: Arc<dyn Fn(PairingState) + Send + Sync>,
    now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    poll_interval: Duration,
}

impl AdbPairingCore {
    fn cancel(&self) {
        let mut guard = self.inner.lock();
        guard.session = None;
        if let Some(handle) = guard.timer.take() {
            handle.abort();
        }
    }

    fn is_current(&self, id: u64) -> bool {
        self.inner
            .lock()
            .session
            .as_ref()
            .is_some_and(|s| s.id == id)
    }

    async fn tick(&self) {
        let mut current = {
            let mut guard = self.inner.lock();
            let Some(session) = guard.session.clone() else {
                return;
            };
            if guard.busy {
                return;
            }
            guard.busy = true;
            session
        };

        let result = self.run_tick(&mut current).await;

        let mut guard = self.inner.lock();
        guard.busy = false;
        match result {
            TickOutcome::None => {}
            TickOutcome::Update(updated) => {
                if guard.session.as_ref().is_some_and(|s| s.id == updated.id) {
                    guard.session = Some(updated);
                }
            }
            TickOutcome::EmitAndKeep(updated, state) => {
                if guard.session.as_ref().is_some_and(|s| s.id == updated.id) {
                    guard.session = Some(updated);
                    drop(guard);
                    (self.changed)(state);
                }
            }
            TickOutcome::Finish(id, state) => {
                if guard.session.as_ref().is_some_and(|s| s.id == id) {
                    guard.session = None;
                    if let Some(handle) = guard.timer.take() {
                        handle.abort();
                    }
                    drop(guard);
                    (self.changed)(state);
                }
            }
        }
    }

    async fn run_tick(&self, current: &mut ActiveSession) -> TickOutcome {
        if (self.now_ms)() - current.started_ms > 120_000 {
            return TickOutcome::Finish(
                current.id,
                PairingState::Error {
                    message: "Pairing timed out".to_string(),
                },
            );
        }
        let Some(adb) = (self.adb_path)().await else {
            return TickOutcome::None;
        };
        if !self.is_current(current.id) {
            return TickOutcome::None;
        }
        let Ok(services) = runner::run_trimmed(
            &*self.runner,
            &adb,
            &["mdns", "services"],
            Duration::from_secs(15),
        )
        .await
        else {
            return TickOutcome::Finish(
                current.id,
                PairingState::Error {
                    message: "Wireless pairing failed. Check the phone and try again.".to_string(),
                },
            );
        };
        if !self.is_current(current.id) {
            return TickOutcome::None;
        }

        let mut emitted_paired = false;
        if !current.paired {
            let Some(pairing) = parse_mdns(&services, "_adb-tls-pairing._tcp", Some(&current.name))
                .into_iter()
                .next()
            else {
                return TickOutcome::None;
            };
            let Ok(result) = runner::run_trimmed(
                &*self.runner,
                &adb,
                &["pair", &pairing.address, &current.password],
                Duration::from_secs(15),
            )
            .await
            else {
                return TickOutcome::Finish(
                    current.id,
                    PairingState::Error {
                        message: "Wireless pairing failed. Check the phone and try again."
                            .to_string(),
                    },
                );
            };
            if !PAIRED_RE.is_match(&result) {
                return TickOutcome::Finish(
                    current.id,
                    PairingState::Error {
                        message: "Wireless pairing failed. Check the phone and try again."
                            .to_string(),
                    },
                );
            }
            current.paired = true;
            current.host = Some(TRAILING_PORT_RE.replace(&pairing.address, "").into_owned());
            if !self.is_current(current.id) {
                return TickOutcome::None;
            }
            emitted_paired = true;
        }

        let connect = parse_mdns(&services, "_adb-tls-connect._tcp", None)
            .into_iter()
            .find(|item| {
                let host = TRAILING_PORT_RE.replace(&item.address, "");
                current.host.as_deref() == Some(host.as_ref())
            });

        if let Some(connect) = connect
            && self.is_current(current.id)
        {
            if emitted_paired {
                (self.changed)(PairingState::Paired {
                    name: current.name.clone(),
                });
            }
            let Ok(result) = runner::run_trimmed(
                &*self.runner,
                &adb,
                &["connect", &connect.address],
                Duration::from_secs(15),
            )
            .await
            else {
                return TickOutcome::Finish(
                    current.id,
                    PairingState::Error {
                        message: "Wireless pairing failed. Check the phone and try again."
                            .to_string(),
                    },
                );
            };
            if !CONNECTED_RE.is_match(&result) {
                return TickOutcome::Finish(
                    current.id,
                    PairingState::Error {
                        message: "Wireless pairing failed. Check the phone and try again."
                            .to_string(),
                    },
                );
            }
            return TickOutcome::Finish(
                current.id,
                PairingState::Connected {
                    name: current.name.clone(),
                },
            );
        }

        if emitted_paired {
            TickOutcome::EmitAndKeep(
                current.clone(),
                PairingState::Paired {
                    name: current.name.clone(),
                },
            )
        } else {
            TickOutcome::Update(current.clone())
        }
    }
}

impl Drop for AdbPairingCore {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Manages wireless ADB QR pairing sessions and mDNS polling.
///
/// Dropping the last clone cancels any active polling task automatically.
#[derive(Clone)]
pub struct AdbPairingManager {
    core: Arc<AdbPairingCore>,
}

impl fmt::Debug for AdbPairingManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.core.inner.lock();
        f.debug_struct("AdbPairingManager")
            .field("active", &guard.session.is_some())
            .field("poll_interval", &self.core.poll_interval)
            .finish()
    }
}

impl AdbPairingManager {
    /// Create a pairing manager using the system UTC clock and a 1.5s poll interval.
    #[must_use]
    pub fn new(
        runner: Arc<dyn CommandRunner>,
        adb_path: Arc<dyn Fn() -> AdbPathFuture<'static> + Send + Sync>,
        changed: Arc<dyn Fn(PairingState) + Send + Sync>,
    ) -> Self {
        Self::with_clock(
            runner,
            adb_path,
            changed,
            Arc::new(|| chrono::Utc::now().timestamp_millis()),
            Duration::from_millis(1500),
        )
    }

    /// Create a pairing manager with an injectable clock and poll interval.
    #[must_use]
    pub fn with_clock(
        runner: Arc<dyn CommandRunner>,
        adb_path: Arc<dyn Fn() -> AdbPathFuture<'static> + Send + Sync>,
        changed: Arc<dyn Fn(PairingState) + Send + Sync>,
        now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
        poll_interval: Duration,
    ) -> Self {
        Self {
            core: Arc::new(AdbPairingCore {
                inner: Mutex::new(PairingInner {
                    session: None,
                    next_id: 0,
                    busy: false,
                    timer: None,
                }),
                runner,
                adb_path,
                changed,
                now_ms,
                poll_interval,
            }),
        }
    }

    /// Cancel any active pairing session and stop its polling timer.
    pub fn cancel(&self) {
        self.core.cancel();
    }

    /// Start a new ADB wireless debugging QR pairing session.
    pub async fn start(&self) -> Result<PairingStartResult, PlatformError> {
        use rand::Rng;

        self.cancel();
        if (self.core.adb_path)().await.is_none() {
            return Err(PlatformError::Command("adb unavailable".to_string()));
        }

        let mut name_bytes = [0u8; 6];
        let mut pass_bytes = [0u8; 12];
        rand::rng().fill_bytes(&mut name_bytes);
        rand::rng().fill_bytes(&mut pass_bytes);
        let name = format!("streamglass-{}", hex_lower(&name_bytes));
        let password = hex_lower(&pass_bytes);
        let qr_text = format!("WIFI:T:ADB;S:{name};P:{password};;");

        {
            let mut guard = self.core.inner.lock();
            guard.next_id += 1;
            let id = guard.next_id;
            guard.session = Some(ActiveSession {
                id,
                name: name.clone(),
                password,
                started_ms: (self.core.now_ms)(),
                paired: false,
                host: None,
            });
            let weak: Weak<AdbPairingCore> = Arc::downgrade(&self.core);
            let interval = self.core.poll_interval;
            guard.timer = Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(interval);
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;
                loop {
                    ticker.tick().await;
                    let Some(core) = weak.upgrade() else {
                        break;
                    };
                    core.tick().await;
                }
            }));
        }

        (self.core.changed)(PairingState::Waiting { name: name.clone() });
        Ok(PairingStartResult { name, qr_text })
    }

    /// Execute one mDNS poll tick for the active pairing session.
    pub async fn tick(&self) {
        self.core.tick().await;
    }
}

enum TickOutcome {
    None,
    Update(ActiveSession),
    EmitAndKeep(ActiveSession, PairingState),
    Finish(u64, PairingState),
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}
