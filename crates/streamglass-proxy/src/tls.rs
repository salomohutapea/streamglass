//! Upstream and downstream TLS configurations (ring-only), TLS allowlist matching,
//! and TLS failure classification (`backend/service.py:911-953`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{self, Formatter};
use std::io::Cursor;
use std::sync::Arc;

use parking_lot::Mutex;
use regex::Regex;
use rustls::crypto::{CryptoProvider, ring};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::{CertificateDer, ServerName};
use streamglass_core::{EngineState, TlsFailureInfo};

use crate::ProxyError;
use crate::ca::CertAuthority;

const MAX_TRACKED_DEVICES: usize = 1024;
const MAX_TRACKED_FAILURES: usize = 4096;

/// Ensure the ring crypto provider for `rustls` is available.
#[must_use]
pub fn ring_crypto_provider() -> CryptoProvider {
    ring::default_provider()
}

/// Ring-only upstream and downstream TLS configuration builder.
/// Always verifies upstream certificates against OS roots (plus optional test roots).
#[derive(Clone)]
pub struct TlsConfigBuilder {
    root_store: Arc<RootCertStore>,
    /// Upstream client configs by ALPN offer. Reusing one config per offer avoids rebuilding it
    /// per request and lets rustls resume TLS sessions on new upstream connections.
    client_configs: Arc<Mutex<HashMap<Vec<Vec<u8>>, Arc<ClientConfig>>>>,
    /// Downstream (MITM) server configs by CA, fallback host and ALPN offer. A config only holds
    /// a resolver that asks the CA for the leaf certificate at handshake time, so reusing it
    /// never serves a stale certificate.
    server_configs: Arc<Mutex<HashMap<ServerConfigKey, Arc<ServerConfig>>>>,
}

/// `(CA address, fallback host, ALPN offer)`. The cached config keeps its CA alive, so the
/// address cannot be reused by another CA while the entry exists.
type ServerConfigKey = (usize, String, Vec<Vec<u8>>);

/// Cached downstream configs; the cache is dropped when it fills up.
const MAX_SERVER_CONFIGS: usize = 1024;

impl fmt::Debug for TlsConfigBuilder {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsConfigBuilder")
            .field("root_count", &self.root_store.len())
            .finish()
    }
}

impl TlsConfigBuilder {
    /// Load system root certificates from `rustls-native-certs`, optionally adding extra DER
    /// roots (for example synthetic test root CAs in integration tests).
    pub fn try_new(extra_roots: Vec<CertificateDer<'static>>) -> Result<Self, ProxyError> {
        let mut store = RootCertStore::empty();
        let native = rustls_native_certs::load_native_certs();
        for err in &native.errors {
            tracing::debug!(error = %err, "Non-fatal native cert store load warning");
        }
        for cert in native.certs {
            let _ = store.add(cert);
        }
        for cert in extra_roots {
            store.add(cert)?;
        }
        Ok(Self {
            root_store: Arc::new(store),
            client_configs: Arc::new(Mutex::new(HashMap::new())),
            server_configs: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Parse extra PEM-encoded root certificates (intended for local integration tests).
    pub fn with_extra_root_pem(extra_pem: &str) -> Result<Self, ProxyError> {
        let mut extra = Vec::new();
        let mut cursor = Cursor::new(extra_pem.as_bytes());
        for item in rustls_pemfile::certs(&mut cursor) {
            if let Ok(der) = item {
                extra.push(der);
            }
        }
        Self::try_new(extra)
    }

    /// Build a ring-only upstream `rustls::ClientConfig` with strict certificate verification.
    pub fn upstream_client_config(
        &self,
        alpn_protocols: Vec<Vec<u8>>,
    ) -> Result<Arc<ClientConfig>, ProxyError> {
        if let Some(cfg) = self.client_configs.lock().get(&alpn_protocols) {
            return Ok(Arc::clone(cfg));
        }
        let mut cfg = ClientConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(Arc::clone(&self.root_store))
            .with_no_client_auth();
        cfg.alpn_protocols = alpn_protocols.clone();
        let cfg = Arc::new(cfg);
        self.client_configs
            .lock()
            .entry(alpn_protocols)
            .or_insert_with(|| Arc::clone(&cfg));
        Ok(cfg)
    }

    /// Build a ring-only downstream `rustls::ServerConfig` using `CertAuthority` leaf synthesis.
    pub fn downstream_server_config(
        &self,
        ca: &Arc<CertAuthority>,
        fallback_host: &str,
        alpn_protocols: Vec<Vec<u8>>,
    ) -> Result<Arc<ServerConfig>, ProxyError> {
        let key = (
            Arc::as_ptr(ca) as usize,
            fallback_host.to_string(),
            alpn_protocols,
        );
        if let Some(cfg) = self.server_configs.lock().get(&key) {
            return Ok(Arc::clone(cfg));
        }
        let resolver = ca.resolver_for_host(fallback_host);
        let mut cfg = ServerConfig::builder_with_provider(Arc::new(ring_crypto_provider()))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_cert_resolver(resolver);
        cfg.alpn_protocols = key.2.clone();
        // A fresh config per CONNECT never resumed sessions of an earlier connection. Keep it
        // that way now that the config is shared.
        cfg.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
        let cfg = Arc::new(cfg);
        let mut cache = self.server_configs.lock();
        if cache.len() >= MAX_SERVER_CONFIGS {
            cache.clear();
        }
        Ok(Arc::clone(cache.entry(key).or_insert(cfg)))
    }
}

/// Parse an upstream `ServerName<'static>` for `tokio_rustls::TlsConnector`.
pub fn upstream_server_name(host: &str) -> Result<ServerName<'static>, ProxyError> {
    let clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    ServerName::try_from(clean.to_string())
        .map_err(|_| ProxyError::InvalidCa(format!("Invalid TLS server name: {host}")))
}

/// Compile `settings.tls_domains` wildcard patterns using the exact rules in `streamglass-core`.
#[must_use]
pub fn compile_tls_allowlist(domains: &[String]) -> Vec<Regex> {
    EngineState::tls_patterns_for(domains)
        .into_iter()
        .filter_map(|p| Regex::new(&p).ok())
        .collect()
}

/// The compiled [`compile_tls_allowlist`] patterns of the last `tls_domains` list seen, so a
/// CONNECT does not recompile them. Keyed on the list itself, so an edit can never be missed.
#[derive(Debug, Default)]
pub struct TlsAllowlistCache {
    last: Mutex<Option<(Vec<String>, Arc<Vec<Regex>>)>>,
}

impl TlsAllowlistCache {
    /// The cached patterns when they were compiled from exactly `domains`.
    #[must_use]
    pub fn lookup(&self, domains: &[String]) -> Option<Arc<Vec<Regex>>> {
        self.last
            .lock()
            .as_ref()
            .filter(|(cached, _)| cached.as_slice() == domains)
            .map(|(_, patterns)| Arc::clone(patterns))
    }

    /// Compile `domains` and remember the result.
    pub fn compile(&self, domains: Vec<String>) -> Arc<Vec<Regex>> {
        let patterns = Arc::new(compile_tls_allowlist(&domains));
        *self.last.lock() = Some((domains, Arc::clone(&patterns)));
        patterns
    }
}

/// Check if `(host, port)` matches any allowlisted TLS inspection pattern.
#[must_use]
pub fn is_host_allowlisted(patterns: &[Regex], host: &str, port: u16) -> bool {
    let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
    if clean.is_empty() {
        return false;
    }
    let authority = if clean.contains(':') {
        format!("[{clean}]:{port}")
    } else {
        format!("{clean}:{port}")
    };
    patterns
        .iter()
        .any(|re| re.is_match(&authority) || re.is_match(clean))
}

/// Tracks per-device TLS handshakes and failures to classify `untrusted-ca` vs
/// `pinning` vs `protocol` (`backend/service.py:911-953`).
#[derive(Debug, Default)]
pub struct TlsFailureTracker {
    inner: Mutex<TlsTrackerState>,
}

#[derive(Debug, Default)]
struct TlsTrackerState {
    ok_devices: HashSet<String>,
    ok_order: VecDeque<String>,
    failure_counts: HashMap<(String, String), u64>,
    failure_order: VecDeque<(String, String)>,
}

impl TlsTrackerState {
    fn record_device_success(&mut self, device: &str, max_devices: usize) {
        if self.ok_devices.contains(device) {
            if let Some(pos) = self.ok_order.iter().position(|d| d == device) {
                self.ok_order.remove(pos);
                self.ok_order.push_back(device.to_string());
            }
            return;
        }
        while self.ok_devices.len() >= max_devices.max(1) {
            if let Some(oldest) = self.ok_order.pop_front() {
                self.ok_devices.remove(&oldest);
            } else {
                break;
            }
        }
        let owned = device.to_string();
        self.ok_order.push_back(owned.clone());
        self.ok_devices.insert(owned);
    }

    fn increment_failure(&mut self, key: (String, String), max_failures: usize) -> u64 {
        if let Some(count) = self.failure_counts.get_mut(&key) {
            *count = count.saturating_add(1);
            let next = *count;
            if let Some(pos) = self.failure_order.iter().position(|k| k == &key) {
                self.failure_order.remove(pos);
                self.failure_order.push_back(key);
            }
            return next;
        }
        while self.failure_counts.len() >= max_failures.max(1) {
            if let Some(oldest) = self.failure_order.pop_front() {
                self.failure_counts.remove(&oldest);
            } else {
                break;
            }
        }
        self.failure_order.push_back(key.clone());
        self.failure_counts.insert(key, 1);
        1
    }
}

impl TlsFailureTracker {
    /// Create a new bounded TLS failure tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record that `device` completed at least one intercepted TLS handshake.
    pub fn record_client_success(&self, device: &str) {
        if !device.is_empty() {
            self.inner
                .lock()
                .record_device_success(device, MAX_TRACKED_DEVICES);
        }
    }

    /// Classify a TLS handshake failure (`service.py:911-925`).
    #[must_use]
    pub fn classify_failure(
        &self,
        side: &str,
        reason: &str,
        device: &str,
        host: &str,
    ) -> &'static str {
        let text = reason.to_ascii_lowercase();
        if side == "server" {
            return if [
                "protocol",
                "does not speak tls",
                "no shared cipher",
                "handshake failure",
                "handshakefailure",
                "corrupt",
                "invalid message",
                "invalid content",
                "peer is incompatible",
                "inappropriate",
                "version",
                "unsupported",
                "unsolicited",
                "unexpected message",
            ]
            .iter()
            .any(|w| text.contains(w))
            {
                "protocol"
            } else {
                "unknown"
            };
        }

        let mut state = self.inner.lock();
        let key = (device.to_string(), host.to_string());
        let count = state.increment_failure(key, MAX_TRACKED_FAILURES);
        let device_ok = state.ok_devices.contains(device);

        if text.contains("disconnected during the handshake")
            || text.contains("closed")
            || text.contains("eof")
            || text.contains("end of file")
            || text.contains("broken pipe")
            || text.contains("connection reset")
        {
            return if device_ok { "pinning" } else { "untrusted-ca" };
        }
        if [
            "unknown ca",
            "unknown_ca",
            "unknownca",
            "bad certificate",
            "badcertificate",
            "certificate unknown",
            "certificateunknown",
            "does not trust",
        ]
        .iter()
        .any(|w| text.contains(w))
        {
            return if count > 1 && device_ok {
                "pinning"
            } else {
                "untrusted-ca"
            };
        }
        if [
            "protocol",
            "does not speak tls",
            "no shared cipher",
            "handshake failure",
            "handshakefailure",
            "version",
            "corrupt",
            "invalid message",
        ]
        .iter()
        .any(|w| text.contains(w))
        {
            return "protocol";
        }
        "unknown"
    }

    /// Build a [`TlsFailureInfo`] record entry for a handshake error.
    #[must_use]
    pub fn build_failure_info(
        &self,
        side: &str,
        reason: &str,
        device: &str,
        host: &str,
        at: f64,
    ) -> TlsFailureInfo {
        let likely_cause = self
            .classify_failure(side, reason, device, host)
            .to_string();
        TlsFailureInfo {
            side: side.to_string(),
            reason: reason.to_string(),
            at,
            likely_cause,
        }
    }

    /// Build a [`TlsFailureInfo`] entry when a client closes immediately after the TLS handshake.
    #[must_use]
    pub fn closed_after_handshake_info(at: f64) -> TlsFailureInfo {
        TlsFailureInfo {
            side: "client".to_string(),
            reason:
                "Client closed the connection after the TLS handshake without sending a request"
                    .to_string(),
            at,
            likely_cause: "closed-after-handshake".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_cache_recompiles_only_when_tls_domains_change() {
        let cache = TlsAllowlistCache::default();
        let first = vec!["*.example.test".to_string()];
        assert!(cache.lookup(&first).is_none(), "nothing cached yet");
        let patterns = cache.compile(first.clone());
        assert!(is_host_allowlisted(&patterns, "api.example.test", 443));
        assert!(!is_host_allowlisted(&patterns, "api.other.test", 443));

        let hit = cache.lookup(&first).expect("same list hits the cache");
        assert!(Arc::ptr_eq(&hit, &patterns));

        // An edited list misses, and the new patterns replace the old ones.
        let second = vec!["api.other.test".to_string()];
        assert!(cache.lookup(&second).is_none());
        let patterns = cache.compile(second.clone());
        assert!(is_host_allowlisted(&patterns, "api.other.test", 443));
        assert!(!is_host_allowlisted(&patterns, "api.example.test", 443));
        assert!(cache.lookup(&first).is_none());

        // An empty list inspects nothing, exactly as `compile_tls_allowlist` does.
        let empty: Vec<String> = Vec::new();
        assert!(cache.lookup(&empty).is_none());
        let patterns = cache.compile(empty);
        assert!(!is_host_allowlisted(&patterns, "api.other.test", 443));
    }

    #[test]
    fn downstream_server_config_is_reused_per_ca_host_and_alpn() {
        let dir =
            std::env::temp_dir().join(format!("streamglass-tls-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ca = Arc::new(CertAuthority::load_or_generate(&dir).unwrap());
        let other_dir = dir.join("other");
        std::fs::create_dir_all(&other_dir).unwrap();
        let other_ca = Arc::new(CertAuthority::load_or_generate(&other_dir).unwrap());
        let tls = TlsConfigBuilder::try_new(Vec::new()).unwrap();
        let alpn = || vec![b"h2".to_vec(), b"http/1.1".to_vec()];

        let first = tls
            .downstream_server_config(&ca, "a.example.test", alpn())
            .unwrap();
        let again = tls
            .downstream_server_config(&ca, "a.example.test", alpn())
            .unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "same CA, host and ALPN share a config"
        );
        assert_eq!(first.alpn_protocols, alpn());

        let other_host = tls
            .downstream_server_config(&ca, "b.example.test", alpn())
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &other_host));
        let other_alpn = tls
            .downstream_server_config(&ca, "a.example.test", vec![b"http/1.1".to_vec()])
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &other_alpn));
        assert_eq!(other_alpn.alpn_protocols, vec![b"http/1.1".to_vec()]);
        let other = tls
            .downstream_server_config(&other_ca, "a.example.test", alpn())
            .unwrap();
        assert!(
            !Arc::ptr_eq(&first, &other),
            "a different CA never shares a config"
        );

        // The shared config still mints the host's certificate from the CA on demand.
        let leaf = ca.certified_key_for_host("a.example.test").unwrap();
        assert!(!leaf.cert.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tracker_state_evicts_oldest_entries_at_capacity() {
        let mut state = TlsTrackerState::default();
        for idx in 0..5 {
            state.record_device_success(&format!("dev-{idx}"), 3);
            state.increment_failure((format!("dev-{idx}"), "host".to_string()), 3);
        }
        assert_eq!(state.ok_devices.len(), 3);
        assert!(!state.ok_devices.contains("dev-0"));
        assert!(!state.ok_devices.contains("dev-1"));
        assert!(state.ok_devices.contains("dev-4"));

        assert_eq!(state.failure_counts.len(), 3);
        assert!(
            !state
                .failure_counts
                .contains_key(&("dev-0".into(), "host".into()))
        );
        assert!(
            state
                .failure_counts
                .contains_key(&("dev-4".into(), "host".into()))
        );
    }
}
