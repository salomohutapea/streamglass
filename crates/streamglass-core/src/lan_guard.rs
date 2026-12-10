//! 1-to-1 port of `backend/lan_guard.py`: 24h LAN device approval TTL, pending request queue,
//! active connection tracking for revocation/expiry closure, and this-Mac/private destination guard.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, UdpSocket};
use std::str::FromStr;

use ipnet::{IpNet, Ipv4Net, Ipv6Net};

use crate::models::{CoreError, LanDestinationPolicy, LanPendingRequest, Settings};

pub const MAX_DEVICES: usize = 64;
pub const MAX_DESTINATIONS: usize = 100;
pub const MAX_REQUESTS: usize = 32;
pub const REQUEST_TTL_SECONDS: f64 = 5.0 * 60.0;
pub const DEVICE_TTL_SECONDS: f64 = 24.0 * 60.0 * 60.0;

pub const DEV_SERVER_PORTS: &[u16] = &[
    3000, 3001, 4200, 5000, 5173, 7000, 8000, 8080, 8081, 8888, 19000, 19001, 19002, 19006,
];

pub const DEVICE_REFUSED: &str =
    "Device is not approved to use this proxy. Approve it in Streamglass.";

// ---------------------------------------------------------------------------
// Python `fnmatch.fnmatchcase` 1-to-1 matcher
// ---------------------------------------------------------------------------

/// Case-sensitive `fnmatch.fnmatchcase` matching Python's stdlib semantics (`01-backend-spec.md §4.4`):
/// - `*` matches any sequence including `/`, `?`, newlines, and empty
/// - `?` matches any single Unicode scalar
/// - `[seq]` and `[!seq]` character classes; no backslash escape; unclosed `[` is literal
pub fn fnmatch_case(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    fnmatch_chars(&p, &t)
}

#[derive(Clone)]
enum FnToken {
    Star,
    Any,
    Literal(char),
    Class {
        negate: bool,
        ranges: Vec<(char, char)>,
    },
}

fn compile_fnmatch(p: &[char]) -> Vec<FnToken> {
    let mut tokens = Vec::with_capacity(p.len());
    let mut i = 0;
    while i < p.len() {
        match p[i] {
            '*' => {
                if !matches!(tokens.last(), Some(FnToken::Star)) {
                    tokens.push(FnToken::Star);
                }
                i += 1;
            }
            '?' => {
                tokens.push(FnToken::Any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let negate = if j < p.len() && (p[j] == '!' || p[j] == '^') && p[j] == '!' {
                    j += 1;
                    true
                } else {
                    false
                };
                if j < p.len() && p[j] == ']' {
                    j += 1;
                }
                while j < p.len() && p[j] != ']' {
                    j += 1;
                }
                if j >= p.len() {
                    tokens.push(FnToken::Literal('['));
                    i += 1;
                } else {
                    let start = if negate { i + 2 } else { i + 1 };
                    let inner = &p[start..j];
                    let mut ranges = Vec::new();
                    let mut k = 0;
                    while k < inner.len() {
                        if k + 2 < inner.len() && inner[k + 1] == '-' {
                            let lo = inner[k];
                            let hi = inner[k + 2];
                            if lo <= hi {
                                ranges.push((lo, hi));
                            }
                            k += 3;
                        } else {
                            ranges.push((inner[k], inner[k]));
                            k += 1;
                        }
                    }
                    tokens.push(FnToken::Class { negate, ranges });
                    i = j + 1;
                }
            }
            c => {
                tokens.push(FnToken::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

fn fnmatch_chars(p: &[char], t: &[char]) -> bool {
    let tokens = compile_fnmatch(p);
    let mut dp = vec![false; t.len() + 1];
    let mut next = vec![false; t.len() + 1];
    dp[0] = true;
    for tok in &tokens {
        next.fill(false);
        match tok {
            FnToken::Star => {
                let mut seen_true = false;
                for idx in 0..=t.len() {
                    if dp[idx] {
                        seen_true = true;
                    }
                    next[idx] = seen_true;
                }
            }
            FnToken::Any => {
                for idx in 0..t.len() {
                    if dp[idx] {
                        next[idx + 1] = true;
                    }
                }
            }
            FnToken::Literal(c) => {
                for idx in 0..t.len() {
                    if dp[idx] && t[idx] == *c {
                        next[idx + 1] = true;
                    }
                }
            }
            FnToken::Class { negate, ranges } => {
                for idx in 0..t.len() {
                    if dp[idx] {
                        let ch = t[idx];
                        let matched = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                        if matched != *negate {
                            next[idx + 1] = true;
                        }
                    }
                }
            }
        }
        std::mem::swap(&mut dp, &mut next);
    }
    dp[t.len()]
}

// ---------------------------------------------------------------------------
// IP / Address / Host Helpers
// ---------------------------------------------------------------------------

/// Parse an IP string (stripping `[]` and `%scope`), normalizing IPv4-mapped IPv6 to IPv4 (`lan_guard.py:23-28`).
pub fn parse_address(value: &str) -> Option<IpAddr> {
    let trimmed = value.trim().trim_start_matches('[').trim_end_matches(']');
    let without_scope = trimmed.split('%').next().unwrap_or(trimmed);
    let ip = IpAddr::from_str(without_scope).ok()?;
    Some(match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    })
}

/// True when `addr` is a valid non-loopback IP address (`lan_guard.py:37-39`).
pub fn is_lan_client_addr(addr: &str) -> bool {
    parse_address(addr).is_some_and(|ip| !ip.is_loopback())
}

/// Check interface ownership via non-connecting UDP bind probe (`lan_guard.py:42-65`).
pub fn is_this_mac(ip: IpAddr) -> bool {
    if ip.is_loopback() || ip.is_unspecified() {
        return true;
    }
    if ip.is_multicast() {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => UdpSocket::bind(SocketAddr::from((v4, 0))).is_ok(),
        IpAddr::V6(v6) => {
            if is_ipv6_link_local(v6) {
                for scope in 0..=64 {
                    if UdpSocket::bind(SocketAddr::V6(SocketAddrV6::new(v6, 0, 0, scope))).is_ok() {
                        return true;
                    }
                }
                false
            } else {
                UdpSocket::bind(SocketAddr::V6(SocketAddrV6::new(v6, 0, 0, 0))).is_ok()
            }
        }
    }
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ipv6_site_local(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfec0
}

fn is_nat64_well_known(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let prefix: Ipv6Net = "64:ff9b::/96".parse().unwrap();
    if prefix.contains(&v6) {
        let segs = v6.segments();
        let raw = ((segs[6] as u32) << 16) | (segs[7] as u32);
        Some(Ipv4Addr::from(raw))
    } else {
        None
    }
}

fn is_nat64_local_use(v6: Ipv6Addr) -> bool {
    let prefix: Ipv6Net = "64:ff9b:1::/48".parse().unwrap();
    prefix.contains(&v6)
}

fn is_global_ipv4(v4: Ipv4Addr) -> bool {
    // Mirrors Python `ipaddress.IPv4Address.is_global`
    let non_global: &[&str] = &[
        "0.0.0.0/8",
        "10.0.0.0/8",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.0.0.0/24",
        "192.0.2.0/24",
        "192.168.0.0/16",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "224.0.0.0/4",
        "240.0.0.0/4",
        "255.255.255.255/32",
    ];
    if v4 == Ipv4Addr::new(192, 0, 0, 9) || v4 == Ipv4Addr::new(192, 0, 0, 10) {
        return true;
    }
    !non_global.iter().any(|cidr| {
        let net: Ipv4Net = cidr.parse().unwrap();
        net.contains(&v4)
    })
}

fn is_global_ipv6(v6: Ipv6Addr) -> bool {
    // Mirrors Python `ipaddress.IPv6Address.is_global`
    if v6 == Ipv6Addr::new(0x2001, 0x1, 0, 0, 0, 0, 0, 1)
        || v6 == Ipv6Addr::new(0x2001, 0x1, 0, 0, 0, 0, 0, 2)
    {
        return true;
    }
    let non_global: &[&str] = &[
        "::1/128",
        "::/128",
        "::ffff:0:0/96",
        "64:ff9b:1::/48",
        "100::/64",
        "2001::/23",
        "2001:db8::/32",
        "2002::/16",
        "fc00::/7",
        "fe80::/10",
        "fec0::/10",
        "ff00::/8",
    ];
    // Exceptions inside 2001::/23 per Python ipaddress:
    let exceptions_2001: &[&str] = &[
        "2001:3::/32",
        "2001:4:112::/48",
        "2001:20::/28",
        "2001:30::/28",
    ];
    if exceptions_2001
        .iter()
        .any(|c| c.parse::<Ipv6Net>().unwrap().contains(&v6))
    {
        return true;
    }
    !non_global.iter().any(|cidr| {
        let net: Ipv6Net = cidr.parse().unwrap();
        net.contains(&v6)
    })
}

/// True when `ip` is not a public global destination (`lan_guard.py:68-75`).
pub fn is_restricted_addr(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => !is_global_ipv4(v4) || v4.is_multicast(),
        IpAddr::V6(v6) => {
            if let Some(embedded) = is_nat64_well_known(v6) {
                return !is_global_ipv4(embedded) || embedded.is_multicast();
            }
            if is_ipv6_site_local(v6) || is_nat64_local_use(v6) {
                return true;
            }
            !is_global_ipv6(v6) || v6.is_multicast()
        }
    }
}

/// Validate `settings.lanDevices` (`lan_guard.py:78-88`).
pub fn validate_devices(items: &[String]) -> Result<Vec<String>, CoreError> {
    if items.len() > MAX_DEVICES {
        return Err(CoreError::Validation(format!(
            "lanDevices must list at most {MAX_DEVICES} device addresses"
        )));
    }
    let mut devices = Vec::new();
    for item in items {
        let ip = if item.len() <= 64 {
            parse_address(item)
        } else {
            None
        };
        let Some(ip) = ip else {
            return Err(CoreError::Validation(
                "lanDevices must contain device IP addresses".to_string(),
            ));
        };
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() {
            return Err(CoreError::Validation(
                "lanDevices must contain device IP addresses".to_string(),
            ));
        }
        let s = ip.to_string();
        if !devices.contains(&s) {
            devices.push(s);
        }
    }
    Ok(devices)
}

/// Validate `settings.lanAllowedDestinations` (`lan_guard.py:91-111`).
pub fn validate_destinations(items: &[String]) -> Result<Vec<String>, CoreError> {
    if items.len() > MAX_DESTINATIONS {
        return Err(CoreError::Validation(format!(
            "lanAllowedDestinations must list at most {MAX_DESTINATIONS} entries"
        )));
    }
    let mut result = Vec::new();
    for item in items {
        if item.is_empty() || item.chars().count() > 255 {
            return Err(CoreError::Validation(
                "lanAllowedDestinations must contain host patterns, IP addresses or CIDR ranges"
                    .to_string(),
            ));
        }
        let mut text = item.trim().to_ascii_lowercase();
        if let Ok(net) = parse_ip_or_cidr(&text) {
            if net.prefix_len() == 0 {
                return Err(CoreError::Validation(
                    "lanAllowedDestinations cannot allow every address".to_string(),
                ));
            }
            let truncated = net.trunc();
            text = if text.contains('/') {
                truncated.to_string()
            } else {
                truncated.addr().to_string()
            };
        } else if text == "*"
            || text == "*.*"
            || !text.bytes().all(|b| {
                b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'.' | b'*' | b'-' | b'_')
            })
        {
            return Err(CoreError::Validation(
                "lanAllowedDestinations must contain host patterns, IP addresses or CIDR ranges"
                    .to_string(),
            ));
        }
        if !result.contains(&text) {
            result.push(text);
        }
    }
    Ok(result)
}

fn parse_ip_or_cidr(text: &str) -> Result<IpNet, ()> {
    if let Ok(net) = text.parse::<IpNet>() {
        return Ok(net);
    }
    if let Ok(ip) = text.parse::<IpAddr>() {
        return Ok(IpNet::from(ip));
    }
    Err(())
}

/// True when `allowed` permits `host` (name wildcard, IP, or CIDR) (`lan_guard.py:114-127`).
pub fn destination_allowed(allowed: &[String], host: &str) -> bool {
    let host_norm = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let address = parse_address(&host_norm);
    for entry in allowed {
        if let Some(ip) = address {
            if let Ok(net) = parse_ip_or_cidr(entry)
                && net.contains(&ip)
            {
                return true;
            }
        } else if fnmatch_case(entry, &host_norm) {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// LanGuard stateful coordinator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanPruneResult {
    pub expired_ips: Vec<String>,
    pub closed_connection_ids: Vec<String>,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanClientCheckResult {
    pub allowed: bool,
    pub error: Option<String>,
    pub state_changed: bool,
    pub config_persisted: bool,
    pub closed_connection_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanDecisionResult {
    pub address: String,
    pub allowed: bool,
    pub revoked_ips: Vec<String>,
    pub closed_connection_ids: Vec<String>,
}

/// Manages LAN device approval queue, 24h TTL expiry, active connection registry,
/// and destination policy enforcement (`backend/lan_guard.py`).
#[derive(Debug, Default)]
pub struct LanGuard {
    /// Refused LAN devices since launch, in insertion order (max 32, never persisted).
    requests: Vec<LanPendingRequest>,
    /// Live proxy connection IDs keyed by normalized client IP, for closing revoked/expired clients.
    active_connections: HashMap<String, HashSet<String>>,
}

impl LanGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Track an active client connection so revocation/expiry/settings removal can close it.
    pub fn register_connection(&mut self, connection_id: impl Into<String>, client_ip: &str) {
        let Some(ip) = parse_address(client_ip) else {
            return;
        };
        self.active_connections
            .entry(ip.to_string())
            .or_default()
            .insert(connection_id.into());
    }

    /// Untrack a closed client connection.
    pub fn unregister_connection(&mut self, connection_id: &str) {
        for conns in self.active_connections.values_mut() {
            conns.remove(connection_id);
        }
        self.active_connections.retain(|_, conns| !conns.is_empty());
    }

    /// Return all tracked active connection IDs for the given device IP addresses.
    pub fn connections_for_devices(&self, addresses: &[String]) -> Vec<String> {
        let mut ids = Vec::new();
        for addr in addresses {
            if let Some(ip) = parse_address(addr)
                && let Some(set) = self.active_connections.get(&ip.to_string())
            {
                for id in set {
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
            }
        }
        ids
    }

    /// Every tracked connection from a non-loopback (LAN) client. Used when an allowed
    /// destination is removed: connections and tunnels are tracked per client rather than per
    /// destination, so all LAN connections are closed and reconnect through current checks.
    pub fn lan_connection_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .active_connections
            .iter()
            .filter(|(ip, _)| parse_address(ip).is_some_and(|ip| !ip.is_loopback()))
            .flat_map(|(_, set)| set.iter().cloned())
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }

    pub fn requests_snapshot(&self) -> &[LanPendingRequest] {
        &self.requests
    }

    /// Prune expired pending requests and expired 24h device approvals, returning summary (`lan_guard.py:163-165`).
    pub fn summary(
        &mut self,
        settings: &mut Settings,
        now: f64,
    ) -> (Vec<LanPendingRequest>, LanPruneResult) {
        let prune = self.prune(settings, now);
        (self.requests.clone(), prune)
    }

    /// Drop expired approvals (> 24h) and pending requests (> 5m unless denied), keeping `lanDeviceApprovals`
    /// in sync with `lanDevices` (`lan_guard.py:167-198`).
    pub fn prune(&mut self, settings: &mut Settings, now: f64) -> LanPruneResult {
        let before_req = self.requests.len();
        self.requests
            .retain(|entry| entry.denied || (now - entry.first_seen) < REQUEST_TTL_SECONDS);
        let req_changed = self.requests.len() != before_req;

        let mut approvals = std::collections::BTreeMap::new();
        let mut expired = Vec::new();
        for address in &settings.lan_devices {
            let approved = settings
                .lan_device_approvals
                .get(address)
                .copied()
                .filter(|&ts| ts.is_finite() && ts <= now)
                .unwrap_or(now);
            if settings.lan_device_expiry && (now - approved) >= DEVICE_TTL_SECONDS {
                expired.push(address.clone());
            } else {
                approvals.insert(address.clone(), approved);
            }
        }

        let approvals_changed = !expired.is_empty() || approvals != settings.lan_device_approvals;
        if approvals_changed {
            settings
                .lan_devices
                .retain(|addr| approvals.contains_key(addr));
            settings.lan_device_approvals = approvals;
        }
        let closed_connection_ids = if expired.is_empty() {
            Vec::new()
        } else {
            self.connections_for_devices(&expired)
        };
        LanPruneResult {
            expired_ips: expired,
            closed_connection_ids,
            changed: req_changed || approvals_changed,
        }
    }

    /// Check incoming client connection (`lan_guard.py:200-221`).
    pub fn client_connected(
        &mut self,
        settings: &mut Settings,
        client_addr: &str,
        now: f64,
    ) -> LanClientCheckResult {
        let Some(ip) = parse_address(client_addr) else {
            return LanClientCheckResult {
                allowed: false,
                error: Some(DEVICE_REFUSED.to_string()),
                state_changed: false,
                config_persisted: false,
                closed_connection_ids: Vec::new(),
            };
        };
        if ip.is_loopback() {
            return LanClientCheckResult {
                allowed: true,
                error: None,
                state_changed: false,
                config_persisted: false,
                closed_connection_ids: Vec::new(),
            };
        }
        let address = ip.to_string();
        let prune = self.prune(settings, now);
        if settings.lan_devices.contains(&address) {
            return LanClientCheckResult {
                allowed: true,
                error: None,
                state_changed: prune.changed,
                config_persisted: prune.changed && !prune.expired_ips.is_empty(),
                closed_connection_ids: prune.closed_connection_ids,
            };
        }

        if let Some(existing) = self.requests.iter_mut().find(|r| r.address == address) {
            existing.last_seen = now;
            existing.attempts += 1;
            return LanClientCheckResult {
                allowed: false,
                error: Some(DEVICE_REFUSED.to_string()),
                state_changed: true,
                config_persisted: prune.changed,
                closed_connection_ids: prune.closed_connection_ids,
            };
        }

        if self.requests.len() >= MAX_REQUESTS {
            if let Some(denied_idx) = self.requests.iter().position(|r| r.denied) {
                self.requests.remove(denied_idx);
            } else {
                return LanClientCheckResult {
                    allowed: false,
                    error: Some(DEVICE_REFUSED.to_string()),
                    state_changed: prune.changed,
                    config_persisted: prune.changed,
                    closed_connection_ids: prune.closed_connection_ids,
                };
            }
        }

        self.requests.push(LanPendingRequest {
            address,
            first_seen: now,
            last_seen: now,
            attempts: 1,
            denied: false,
        });
        LanClientCheckResult {
            allowed: false,
            error: Some(DEVICE_REFUSED.to_string()),
            state_changed: true,
            config_persisted: prune.changed,
            closed_connection_ids: prune.closed_connection_ids,
        }
    }

    /// Approve or deny a LAN device address (`lan_guard.py:223-245`).
    pub fn decide(
        &mut self,
        settings: &mut Settings,
        address: &str,
        allow: bool,
        now: f64,
    ) -> Result<LanDecisionResult, CoreError> {
        let normalized = validate_devices(&[address.to_string()])?
            .into_iter()
            .next()
            .unwrap();
        let mut prune = self.prune(settings, now);
        let mut revoked_ips = std::mem::take(&mut prune.expired_ips);

        if allow {
            self.requests.retain(|r| r.address != normalized);
            if !settings.lan_devices.contains(&normalized) {
                let mut next = settings.lan_devices.clone();
                next.push(normalized.clone());
                settings.lan_devices = validate_devices(&next)?;
            }
            settings
                .lan_device_approvals
                .insert(normalized.clone(), now);
        } else {
            settings.lan_devices.retain(|item| item != &normalized);
            settings.lan_device_approvals.remove(&normalized);
            if let Some(entry) = self.requests.iter_mut().find(|r| r.address == normalized) {
                entry.denied = true;
            }
            if !revoked_ips.contains(&normalized) {
                revoked_ips.push(normalized.clone());
            }
        }

        let closed_connection_ids = self.connections_for_devices(&revoked_ips);
        Ok(LanDecisionResult {
            address: normalized,
            allowed: allow,
            revoked_ips,
            closed_connection_ids,
        })
    }

    /// Remove devices removed via Settings and return active connection IDs to close.
    pub fn connections_to_close_for_removed(
        &self,
        previous_devices: &[String],
        current_devices: &[String],
    ) -> Vec<String> {
        let current: HashSet<&str> = current_devices.iter().map(String::as_str).collect();
        let removed: Vec<String> = previous_devices
            .iter()
            .filter(|d| !current.contains(d.as_str()))
            .cloned()
            .collect();
        self.connections_for_devices(&removed)
    }

    /// Check destination against this-Mac port boundary and restricted IP policy (`lan_guard.py:247-272`).
    pub fn blocked_reason(
        &self,
        policy: &LanDestinationPolicy,
        host: &str,
        resolved_addrs: &[IpAddr],
        port: u16,
    ) -> Option<String> {
        self.blocked_reason_with_probe(policy, host, resolved_addrs, port, is_this_mac)
    }

    /// Testable variant of [`Self::blocked_reason`] accepting a custom `is_this_mac` probe.
    pub fn blocked_reason_with_probe<F>(
        &self,
        policy: &LanDestinationPolicy,
        host: &str,
        resolved_addrs: &[IpAddr],
        port: u16,
        is_mac_probe: F,
    ) -> Option<String>
    where
        F: Fn(IpAddr) -> bool,
    {
        let parsed: Vec<IpAddr> = resolved_addrs
            .iter()
            .map(|&ip| match ip {
                IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                    Some(v4) => IpAddr::V4(v4),
                    None => IpAddr::V6(v6),
                },
                v4 => v4,
            })
            .collect();

        let translated: Vec<IpAddr> = parsed
            .iter()
            .filter_map(|ip| match ip {
                IpAddr::V6(v6) => is_nat64_well_known(*v6).map(IpAddr::V4),
                _ => None,
            })
            .collect();

        let host_trimmed = host.trim_end_matches('.');
        let own = host_trimmed.eq_ignore_ascii_case("localhost")
            || parsed
                .iter()
                .chain(translated.iter())
                .any(|&ip| is_mac_probe(ip));
        let is_setup_site =
            own && policy.setup_port.is_some_and(|setup_port| {
                port == setup_port && port != policy.management_port && port != policy.proxy_port
            }) && parse_address(host_trimmed)
                .is_some_and(|ip| is_mac_probe(ip) && !ip.is_loopback() && !ip.is_unspecified());

        if own
            && (port == policy.management_port
                || port == policy.proxy_port
                || (!DEV_SERVER_PORTS.contains(&port) && !is_setup_site))
        {
            return Some(format!(
                "Streamglass blocked a LAN device from reaching {host}:{port}: this Mac's services \
are available only on dev-server ports; proxy and management ports are always blocked."
            ));
        }

        if own
            && port != 8081
            && !is_setup_site
            && !(destination_allowed(&policy.allowed_destinations, host)
                || parsed.iter().chain(translated.iter()).any(|&ip| {
                    is_mac_probe(ip)
                        && destination_allowed(&policy.allowed_destinations, &ip.to_string())
                }))
        {
            return Some(format!(
                "Streamglass blocked a LAN device from reaching {host}:{port}: \
approve this Mac as a dev-server destination in Settings → Proxy → LAN destinations."
            ));
        }

        for &addr in &parsed {
            if own && is_mac_probe(addr) {
                continue;
            }
            if is_restricted_addr(addr)
                && !(destination_allowed(&policy.allowed_destinations, host)
                    || destination_allowed(&policy.allowed_destinations, &addr.to_string()))
            {
                let target = if parse_address(host) == Some(addr) {
                    host.to_string()
                } else {
                    format!("{host} ({addr})")
                };
                return Some(format!(
                    "Streamglass blocked a LAN device from reaching {target}: this Mac's own, private and VPN \
addresses need approval in Settings → Proxy → LAN destinations."
                ));
            }
        }
        None
    }

    /// Full flow check (HTTP `requestheaders` & `http_connect`), active even while paused (`lan_guard.py:285-304`).
    pub fn check_flow(
        &mut self,
        settings: &mut Settings,
        management_port: u16,
        client_addr: &str,
        host: &str,
        resolved_addrs: &[IpAddr],
        port: u16,
        now: f64,
    ) -> Result<(), String> {
        self.check_flow_with_prune(
            settings,
            management_port,
            client_addr,
            host,
            resolved_addrs,
            port,
            now,
        )
        .0
    }

    /// Check a flow and return expired connections for the runtime to close.
    pub fn check_flow_with_prune(
        &mut self,
        settings: &mut Settings,
        management_port: u16,
        client_addr: &str,
        host: &str,
        resolved_addrs: &[IpAddr],
        port: u16,
        now: f64,
    ) -> (Result<(), String>, LanPruneResult) {
        self.check_flow_with_prune_and_setup_port(
            settings,
            management_port,
            None,
            client_addr,
            host,
            resolved_addrs,
            port,
            now,
        )
    }

    /// Check a flow, allowing plain-HTTP requests to Streamglass's own active phone setup site.
    #[allow(clippy::too_many_arguments)]
    pub fn check_flow_with_prune_and_setup_port(
        &mut self,
        settings: &mut Settings,
        management_port: u16,
        setup_port: Option<u16>,
        client_addr: &str,
        host: &str,
        resolved_addrs: &[IpAddr],
        port: u16,
        now: f64,
    ) -> (Result<(), String>, LanPruneResult) {
        let prune = self.prune(settings, now);
        let Some(ip) = parse_address(client_addr) else {
            return (Err(DEVICE_REFUSED.to_string()), prune);
        };
        if ip.is_loopback() {
            return (Ok(()), prune);
        }
        let normalized_client = ip.to_string();
        if !settings.lan_devices.contains(&normalized_client) {
            return (Err(DEVICE_REFUSED.to_string()), prune);
        }
        let policy = LanDestinationPolicy {
            management_port,
            proxy_port: settings.proxy_port,
            allowed_destinations: settings.lan_allowed_destinations.clone(),
            setup_port,
        };
        if let Some(reason) = self.blocked_reason(&policy, host, resolved_addrs, port) {
            return (Err(reason), prune);
        }
        (Ok(()), prune)
    }

    /// Anti-DNS-rebinding peer recheck in `server_connected` (`lan_guard.py:321-333`).
    pub fn check_connected_peer(
        &self,
        settings: &Settings,
        management_port: u16,
        client_addr: &str,
        host: &str,
        peer_ip: IpAddr,
        port: u16,
    ) -> Option<String> {
        self.check_connected_peer_with_setup_port(
            settings,
            management_port,
            None,
            client_addr,
            host,
            peer_ip,
            port,
        )
    }

    /// Anti-DNS-rebinding peer recheck allowing Streamglass's own active phone setup site.
    #[allow(clippy::too_many_arguments)]
    pub fn check_connected_peer_with_setup_port(
        &self,
        settings: &Settings,
        management_port: u16,
        setup_port: Option<u16>,
        client_addr: &str,
        host: &str,
        peer_ip: IpAddr,
        port: u16,
    ) -> Option<String> {
        let Some(client_ip) = parse_address(client_addr) else {
            return Some(DEVICE_REFUSED.to_string());
        };
        if client_ip.is_loopback() {
            return None;
        }
        if !settings.lan_devices.contains(&client_ip.to_string()) {
            return Some(DEVICE_REFUSED.to_string());
        }
        let policy = LanDestinationPolicy {
            management_port,
            proxy_port: settings.proxy_port,
            allowed_destinations: settings.lan_allowed_destinations.clone(),
            setup_port,
        };
        self.blocked_reason(&policy, host, &[peer_ip], port)
    }
}
