//! In-process TCP socket owner scan for macOS client attribution.
//!
//! `lsof` takes hundreds of milliseconds per scan. A client that opens a connection, gets a
//! fast proxy-generated reply and closes the socket is gone before such a scan finishes, so
//! the capture is left unattributed. Enumerating socket descriptors through `libproc`
//! completes in a few milliseconds and can be limited to known candidate processes.
//!
//! # Technical Justification for `unsafe`
//!
//! Per-process socket descriptors are exposed only through the C `libproc` API in
//! `libSystem` (`proc_listallpids`, `proc_pidinfo`, `proc_pidfdinfo`). The Rust standard
//! library has no binding for it. The FFI calls are isolated in `mod imp`, write only into
//! buffers owned and sized by this module, and results are decoded by the safe
//! [`parse_tcp_socket_info`] function.

use std::net::{Ipv4Addr, Ipv6Addr};

use crate::applications::{ApplicationSocket, SocketEndpoint, host_address};

/// Size of `struct socket_fdinfo` in `<sys/proc_info.h>`.
pub const SOCKET_FDINFO_SIZE: usize = 792;

const SOI_KIND_OFFSET: usize = 256;
const SOCKINFO_TCP: i32 = 2;
const FOREIGN_PORT_OFFSET: usize = 264;
const LOCAL_PORT_OFFSET: usize = 268;
const VFLAG_OFFSET: usize = 288;
const FOREIGN_ADDR_OFFSET: usize = 296;
const LOCAL_ADDR_OFFSET: usize = 312;
/// IPv4 addresses sit after three padding words inside `struct in4in6_addr`.
const IPV4_IN_ADDR_OFFSET: usize = 12;
const TCP_STATE_OFFSET: usize = 344;
const INI_IPV4: u8 = 0x1;
const INI_IPV6: u8 = 0x2;
/// `TSI_S_ESTABLISHED` through `TSI_S_FIN_WAIT_2`, matching the `lsof` states accepted for
/// attribution (the socket still belongs to a process that can receive the reply).
const ATTRIBUTABLE_TCP_STATES: std::ops::RangeInclusive<i32> = 4..=9;

fn read_i32(buf: &[u8], offset: usize) -> Option<i32> {
    let bytes = buf.get(offset..offset + 4)?;
    Some(i32::from_ne_bytes(bytes.try_into().ok()?))
}

/// Ports are stored in network byte order in the low 16 bits of an `int`.
fn read_port(buf: &[u8], offset: usize) -> Option<u16> {
    let bytes = buf.get(offset..offset + 2)?;
    let port = u16::from_be_bytes([bytes[0], bytes[1]]);
    (port > 0).then_some(port)
}

fn read_addr(buf: &[u8], offset: usize, vflag: u8) -> Option<String> {
    let text = if vflag & INI_IPV4 != 0 {
        let start = offset + IPV4_IN_ADDR_OFFSET;
        let b = buf.get(start..start + 4)?;
        Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()
    } else if vflag & INI_IPV6 != 0 {
        let b: [u8; 16] = buf.get(offset..offset + 16)?.try_into().ok()?;
        Ipv6Addr::from(b).to_string()
    } else {
        return None;
    };
    host_address(&text)
}

/// Decode a raw `struct socket_fdinfo` into `(local, foreign)` endpoints for an attributable
/// TCP socket. Returns `None` for other socket kinds, closed or listening sockets, and
/// malformed buffers.
#[must_use]
pub fn parse_tcp_socket_info(buf: &[u8]) -> Option<(SocketEndpoint, SocketEndpoint)> {
    if buf.len() < SOCKET_FDINFO_SIZE || read_i32(buf, SOI_KIND_OFFSET)? != SOCKINFO_TCP {
        return None;
    }
    if !ATTRIBUTABLE_TCP_STATES.contains(&read_i32(buf, TCP_STATE_OFFSET)?) {
        return None;
    }
    let vflag = *buf.get(VFLAG_OFFSET)?;
    let local = SocketEndpoint {
        host: read_addr(buf, LOCAL_ADDR_OFFSET, vflag)?,
        port: read_port(buf, LOCAL_PORT_OFFSET)?,
    };
    let foreign = SocketEndpoint {
        host: read_addr(buf, FOREIGN_ADDR_OFFSET, vflag)?,
        port: read_port(buf, FOREIGN_PORT_OFFSET)?,
    };
    Some((local, foreign))
}

/// Source of TCP sockets connected to the proxy, keyed by owning process.
pub trait SocketOwnerSource: Send + Sync {
    /// Return attributable TCP sockets whose remote port is `port`. With `pids`, inspect only
    /// those processes. Returns `None` when the source cannot scan on this host.
    fn sockets(&self, port: u16, pids: Option<&[u32]>) -> Option<Vec<ApplicationSocket>>;
}

/// [`SocketOwnerSource`] backed by macOS `libproc`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LibprocSocketSource;

impl SocketOwnerSource for LibprocSocketSource {
    fn sockets(&self, port: u16, pids: Option<&[u32]>) -> Option<Vec<ApplicationSocket>> {
        imp::sockets(port, pids)
    }
}

/// Return the native socket source for the current host, if one exists.
#[must_use]
pub fn default_socket_source() -> Option<std::sync::Arc<dyn SocketOwnerSource>> {
    if cfg!(target_os = "macos") {
        Some(std::sync::Arc::new(LibprocSocketSource))
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::{c_int, c_void};

    use super::{SOCKET_FDINFO_SIZE, parse_tcp_socket_info};
    use crate::applications::ApplicationSocket;

    const PROC_PIDLISTFDS: c_int = 1;
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    const PROX_FDTYPE_SOCKET: u32 = 2;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcFdInfo {
        proc_fd: i32,
        proc_fdtype: u32,
    }

    // Exported by libSystem, which every macOS binary links.
    unsafe extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: c_int) -> c_int;
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
        fn proc_pidfdinfo(
            pid: c_int,
            fd: c_int,
            flavor: c_int,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
    }

    fn all_pids() -> Option<Vec<u32>> {
        // SAFETY: a null buffer with size 0 asks only for the current process count.
        let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return None;
        }
        let capacity = usize::try_from(count).ok()? + 64;
        let mut pids = vec![0 as c_int; capacity];
        let bytes = c_int::try_from(capacity * size_of::<c_int>()).ok()?;
        // SAFETY: `pids` owns `bytes` writable bytes for the duration of the call.
        let filled = unsafe { proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if filled <= 0 {
            return None;
        }
        pids.truncate(usize::try_from(filled).ok()?.min(capacity));
        Some(
            pids.into_iter()
                .filter_map(|p| u32::try_from(p).ok())
                .filter(|p| *p > 0)
                .collect(),
        )
    }

    fn socket_fds(pid: c_int) -> Vec<i32> {
        // SAFETY: a null buffer asks for the size needed to list the descriptors.
        let needed = unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        let Ok(needed) = usize::try_from(needed) else {
            return Vec::new();
        };
        if needed == 0 {
            return Vec::new();
        }
        // Leave room for descriptors opened between the two calls.
        let capacity = needed / size_of::<ProcFdInfo>() + 16;
        let mut fds = vec![ProcFdInfo::default(); capacity];
        let Ok(bytes) = c_int::try_from(capacity * size_of::<ProcFdInfo>()) else {
            return Vec::new();
        };
        // SAFETY: `fds` owns `bytes` writable bytes of `#[repr(C)]` `proc_fdinfo` entries.
        let filled =
            unsafe { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
        let Ok(filled) = usize::try_from(filled) else {
            return Vec::new();
        };
        fds.truncate((filled / size_of::<ProcFdInfo>()).min(capacity));
        fds.into_iter()
            .filter(|f| f.proc_fdtype == PROX_FDTYPE_SOCKET)
            .map(|f| f.proc_fd)
            .collect()
    }

    fn push_process_sockets(pid: u32, port: u16, out: &mut Vec<ApplicationSocket>) {
        let Ok(raw_pid) = c_int::try_from(pid) else {
            return;
        };
        let mut buf = vec![0u8; SOCKET_FDINFO_SIZE];
        let size = c_int::try_from(SOCKET_FDINFO_SIZE).unwrap_or(c_int::MAX);
        for fd in socket_fds(raw_pid) {
            // SAFETY: `buf` owns `SOCKET_FDINFO_SIZE` writable bytes, the size of
            // `struct socket_fdinfo`.
            let written = unsafe {
                proc_pidfdinfo(
                    raw_pid,
                    fd,
                    PROC_PIDFDSOCKETINFO,
                    buf.as_mut_ptr().cast(),
                    size,
                )
            };
            if written != size {
                continue;
            }
            if let Some((source, destination)) = parse_tcp_socket_info(&buf)
                && destination.port == port
            {
                out.push(ApplicationSocket {
                    pid,
                    command: String::new(),
                    source,
                    destination,
                });
            }
        }
    }

    pub(super) fn sockets(port: u16, pids: Option<&[u32]>) -> Option<Vec<ApplicationSocket>> {
        let mut out = Vec::new();
        match pids {
            Some(list) => {
                for pid in list {
                    push_process_sockets(*pid, port, &mut out);
                }
            }
            None => {
                for pid in all_pids()? {
                    push_process_sockets(pid, port, &mut out);
                }
            }
        }
        Some(out)
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use crate::applications::ApplicationSocket;

    pub(super) fn sockets(_port: u16, _pids: Option<&[u32]>) -> Option<Vec<ApplicationSocket>> {
        None
    }
}
