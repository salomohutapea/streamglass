//! This Mac's current LAN IPv4 addresses, best one first.
//!
//! The first address is what Streamglass shows, encodes in the setup QR code and accepts on the
//! setup page, so it must be one a phone on the same network can reach. Addresses change whenever
//! the Mac joins another network; [`list`] is one system call and cheap enough to poll.
//!
//! # Technical Justification for `unsafe`
//!
//! The Rust standard library cannot enumerate network interfaces. `getifaddrs(3)` returns a linked
//! list that must be read through raw pointers and released with `freeifaddrs`. The FFI is isolated
//! in `mod imp`, which copies every value into owned Rust types before freeing the list.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

/// One IPv4 address of an interface that is up and not loopback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceAddress {
    /// BSD interface name such as `en0`.
    pub name: String,
    pub address: Ipv4Addr,
    /// Tunnels such as VPNs. Other devices on the local network cannot reach these addresses.
    pub point_to_point: bool,
}

/// Current LAN IPv4 addresses, the most reachable first. Empty when the Mac is offline.
#[must_use]
pub fn list() -> Vec<String> {
    rank(imp::interface_addresses(), default_route_address())
}

/// Order `interfaces` by how likely a phone on the same network can reach them: hardware
/// interfaces before virtual ones, tunnels and self-assigned addresses last. Between equals the
/// one carrying the default route wins, then system order.
#[must_use]
pub fn rank(mut interfaces: Vec<InterfaceAddress>, default_route: Option<Ipv4Addr>) -> Vec<String> {
    interfaces.sort_by_key(|item| {
        (
            item.address.is_link_local(),
            item.point_to_point,
            is_virtual(&item.name),
            Some(item.address) != default_route,
        )
    });
    let mut seen = HashSet::new();
    interfaces
        .into_iter()
        .filter(|item| seen.insert(item.address))
        .map(|item| item.address.to_string())
        .collect()
}

/// Bridges and adapters created by virtual machines, containers and Internet Sharing.
fn is_virtual(name: &str) -> bool {
    [
        "bridge", "vmenet", "vmnet", "vnic", "utun", "docker", "veth", "virbr", "feth",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

/// Local address the system would use to reach the internet. Connecting a UDP socket only selects
/// a route; nothing is sent (192.0.2.1 is a reserved documentation address).
fn default_route_address() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(addr) if !addr.ip().is_unspecified() => Some(*addr.ip()),
        _ => None,
    }
}

#[cfg(unix)]
mod imp {
    use std::ffi::CStr;
    use std::net::Ipv4Addr;

    use super::InterfaceAddress;

    pub(super) fn interface_addresses() -> Vec<InterfaceAddress> {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        // SAFETY: `head` is a valid out-pointer; on success it owns a list freed below.
        if unsafe { libc::getifaddrs(&mut head) } != 0 {
            return Vec::new();
        }
        let mut found = Vec::new();
        let mut cursor = head;
        while !cursor.is_null() {
            // SAFETY: `cursor` is a non-null node of the list, which stays allocated until
            // `freeifaddrs`.
            let entry = unsafe { &*cursor };
            cursor = entry.ifa_next;
            #[allow(clippy::cast_possible_wrap)]
            let flags = entry.ifa_flags as libc::c_int;
            if flags & libc::IFF_UP == 0 || flags & libc::IFF_LOOPBACK != 0 {
                continue;
            }
            if entry.ifa_addr.is_null() || entry.ifa_name.is_null() {
                continue;
            }
            // SAFETY: `ifa_addr` is non-null and always holds at least a `sockaddr` header.
            let family = unsafe { (*entry.ifa_addr).sa_family };
            if libc::c_int::from(family) != libc::AF_INET {
                continue;
            }
            // SAFETY: an `AF_INET` address is a `sockaddr_in`; it is copied without assuming
            // alignment.
            let socket_address =
                unsafe { std::ptr::read_unaligned(entry.ifa_addr.cast::<libc::sockaddr_in>()) };
            // SAFETY: `ifa_name` is a non-null NUL-terminated string owned by the list.
            let name = unsafe { CStr::from_ptr(entry.ifa_name) };
            let address = Ipv4Addr::from(u32::from_be(socket_address.sin_addr.s_addr));
            if address.is_loopback() || address.is_unspecified() {
                continue;
            }
            found.push(InterfaceAddress {
                name: name.to_string_lossy().into_owned(),
                address,
                point_to_point: flags & libc::IFF_POINTOPOINT != 0,
            });
        }
        // SAFETY: `head` came from the successful `getifaddrs` call and is freed exactly once.
        unsafe { libc::freeifaddrs(head) };
        found
    }
}

#[cfg(not(unix))]
mod imp {
    use super::InterfaceAddress;

    pub(super) fn interface_addresses() -> Vec<InterfaceAddress> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(name: &str, address: [u8; 4], point_to_point: bool) -> InterfaceAddress {
        InterfaceAddress {
            name: name.into(),
            address: Ipv4Addr::from(address),
            point_to_point,
        }
    }

    #[test]
    fn wifi_ranks_above_vpn_virtual_and_self_assigned_addresses() {
        let interfaces = vec![
            interface("utun4", [10, 8, 0, 2], true),
            interface("bridge100", [192, 168, 64, 1], false),
            interface("en5", [169, 254, 10, 1], false),
            interface("en0", [192, 168, 1, 20], false),
        ];
        // A full-tunnel VPN owns the default route, but phones still need the Wi-Fi address.
        assert_eq!(
            rank(interfaces, Some(Ipv4Addr::new(10, 8, 0, 2))),
            ["192.168.1.20", "192.168.64.1", "10.8.0.2", "169.254.10.1"]
        );
    }

    #[test]
    fn default_route_decides_between_two_hardware_interfaces() {
        let interfaces = vec![
            interface("en0", [192, 168, 1, 20], false),
            interface("en7", [10, 0, 0, 5], false),
        ];
        assert_eq!(
            rank(interfaces.clone(), Some(Ipv4Addr::new(10, 0, 0, 5))),
            ["10.0.0.5", "192.168.1.20"]
        );
        assert_eq!(rank(interfaces, None), ["192.168.1.20", "10.0.0.5"]);
    }

    #[test]
    fn duplicate_addresses_are_listed_once_and_offline_is_empty() {
        let twice = vec![
            interface("en0", [192, 168, 1, 20], false),
            interface("en1", [192, 168, 1, 20], false),
        ];
        assert_eq!(rank(twice, None), ["192.168.1.20"]);
        assert!(rank(Vec::new(), None).is_empty());
    }
}
