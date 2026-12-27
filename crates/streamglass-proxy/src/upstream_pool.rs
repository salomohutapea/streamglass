//! Upstream connection reuse scoped to one client connection.
//!
//! mitmproxy keeps a server connection for as long as the client connection that opened it, and
//! the Python engine inherits that behaviour. This module does the same for the Rust proxy: each
//! accepted client connection owns a small pool of upstream HTTP/1.1 and HTTP/2 senders keyed by
//! the dial target, so keep-alive clients reuse their server connection instead of opening (and
//! leaving in `TIME_WAIT`) a fresh TCP/TLS connection per request.
//!
//! Connections are never shared across client connections: LAN-guard decisions, Android alias
//! routing, and connection-bound server state (for example NTLM) stay per client. When the client
//! connection closes, its pool is dropped and the upstream connections close with it, so servers
//! still see the client go away.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use hyper::client::conn::{http1, http2};
use parking_lot::{Mutex, RwLock};

use crate::sse_stream::ProxyBoxBody;

/// Idle HTTP/1.1 senders kept per dial target for one client connection. Busy senders (a response
/// body still streaming) count too; once the limit is reached, extra connections close after their
/// response completes.
pub(crate) const MAX_SENDERS_PER_TARGET: usize = 8;

/// Upstream connections left unused for longer than this are dropped at the next checkout.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// What an upstream connection is bound to. Two requests may share a connection only when they
/// dial the same address with the same TLS server name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct UpstreamKey {
    pub tls: bool,
    /// `host:port` actually dialled (after Android alias routing).
    pub dial: String,
    /// TLS server name / logical host from the request URL.
    pub host: String,
    /// Restricted ALPN offers (for example WebSocket upgrades) must not share a connection.
    pub alpn: &'static str,
    /// [`UpstreamPools::network`] when the request started, so nothing opened on a previous
    /// network is reused.
    pub network: u64,
}

pub(crate) enum UpstreamSender {
    H1(http1::SendRequest<ProxyBoxBody>),
    H2(http2::SendRequest<ProxyBoxBody>),
}

impl UpstreamSender {
    pub fn is_h2(&self) -> bool {
        matches!(self, Self::H2(_))
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::H1(s) => s.is_closed(),
            Self::H2(s) => s.is_closed(),
        }
    }

    fn is_ready(&self) -> bool {
        match self {
            Self::H1(s) => s.is_ready(),
            Self::H2(s) => s.is_ready(),
        }
    }
}

struct PooledSender {
    sender: UpstreamSender,
    peer_ip: IpAddr,
    last_used: Instant,
}

/// Upstream senders owned by one client connection.
#[derive(Default)]
pub(crate) struct ConnUpstreamPool {
    network: Arc<AtomicU64>,
    targets: Mutex<HashMap<UpstreamKey, Vec<PooledSender>>>,
}

impl ConnUpstreamPool {
    /// Take a sender that can accept a request right now, with the peer address it is connected
    /// to. HTTP/2 senders are cloned (the connection multiplexes); HTTP/1.1 senders are removed
    /// from the pool until [`Self::checkin`].
    pub fn checkout(&self, key: &UpstreamKey) -> Option<(UpstreamSender, IpAddr)> {
        let mut targets = self.targets.lock();
        let entries = targets.get_mut(key)?;
        let now = Instant::now();
        entries.retain(|entry| {
            !entry.sender.is_closed()
                && (now.duration_since(entry.last_used) < IDLE_TIMEOUT
                    || (!entry.sender.is_h2() && !entry.sender.is_ready()))
        });
        let found = entries.iter().position(|entry| entry.sender.is_ready());
        let result = match found {
            Some(index) => {
                let entry = &mut entries[index];
                entry.last_used = now;
                match &entry.sender {
                    UpstreamSender::H2(sender) => {
                        Some((UpstreamSender::H2(sender.clone()), entry.peer_ip))
                    }
                    UpstreamSender::H1(_) => {
                        let entry = entries.swap_remove(index);
                        Some((entry.sender, entry.peer_ip))
                    }
                }
            }
            None => None,
        };
        if entries.is_empty() {
            targets.remove(key);
        }
        result
    }

    /// Return a sender after its request was handed to the connection. HTTP/1.1 senders become
    /// reusable once hyper finishes the response body; until then [`Self::checkout`] skips them.
    pub fn checkin(&self, key: UpstreamKey, sender: UpstreamSender, peer_ip: IpAddr) {
        if sender.is_closed() {
            return;
        }
        let mut targets = self.targets.lock();
        // Checked under the lock so a network change cannot clear the pool in between.
        if key.network != self.network.load(Ordering::Acquire) {
            return;
        }
        let entries = targets.entry(key).or_default();
        entries.retain(|entry| !entry.sender.is_closed());
        if sender.is_h2() {
            // Drop draining/unready H2 entries so a healthy replacement can take their place.
            entries.retain(|entry| !entry.sender.is_h2() || entry.sender.is_ready());
            // One multiplexed connection per target is enough; keep the existing ready one.
            if entries.iter().any(|entry| entry.sender.is_h2()) {
                return;
            }
        } else if entries.len() >= MAX_SENDERS_PER_TARGET {
            return;
        }
        entries.push(PooledSender {
            sender,
            peer_ip,
            last_used: Instant::now(),
        });
    }

    /// Evict any closed or draining HTTP/2 senders for `key` after a reused send fails.
    pub fn evict_unready_h2(&self, key: &UpstreamKey) {
        let mut targets = self.targets.lock();
        if let Some(entries) = targets.get_mut(key) {
            entries.retain(|entry| {
                !entry.sender.is_closed() && (!entry.sender.is_h2() || entry.sender.is_ready())
            });
            if entries.is_empty() {
                targets.remove(key);
            }
        }
    }
}

/// Pools for every live client connection, keyed by connection id.
#[derive(Default)]
pub(crate) struct UpstreamPools {
    /// Counts network changes; part of every [`UpstreamKey`].
    network: Arc<AtomicU64>,
    /// Read on every request, written only when a client connection opens or closes.
    conns: RwLock<HashMap<String, Arc<ConnUpstreamPool>>>,
}

impl UpstreamPools {
    /// Called when a client connection is accepted.
    pub fn register(&self, conn_id: &str) {
        let pool = ConnUpstreamPool {
            network: Arc::clone(&self.network),
            targets: Mutex::default(),
        };
        self.conns
            .write()
            .insert(conn_id.to_string(), Arc::new(pool));
    }

    pub fn network(&self) -> u64 {
        self.network.load(Ordering::Acquire)
    }

    /// Stop reusing every current upstream connection. Idle ones close now; busy ones close after
    /// their response completes.
    pub fn network_changed(&self) {
        self.network.fetch_add(1, Ordering::AcqRel);
        for pool in self.conns.read().values() {
            let dropped = std::mem::take(&mut *pool.targets.lock());
            drop(dropped);
        }
    }

    /// Called when a client connection closes. Dropping the pool drops its senders, which closes
    /// idle upstream connections and lets busy ones close after their response completes.
    pub fn unregister(&self, conn_id: &str) {
        let pool = self.conns.write().remove(conn_id);
        drop(pool);
    }

    /// The pool for a live client connection. Requests without one (for example replays) dial a
    /// fresh connection as before.
    pub fn get(&self, conn_id: &str) -> Option<Arc<ConnUpstreamPool>> {
        self.conns.read().get(conn_id).cloned()
    }
}
