//! Client/process/device attribution (`applications.mjs` 1-to-1 port) with cross-platform
//! backend dispatch.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::devices;
use crate::os::{HostCapabilities, HostPlatform};
use crate::runner::{self, CommandRunner};
use crate::socket_owners::SocketOwnerSource;

const RENDER_ICON_JXA: &str = r#"ObjC.import('AppKit'); function run(paths) {
  for (const file of paths) {
    const source = $.NSImage.alloc.initWithContentsOfFile(file);
    if (!source || source.isValid !== true) continue;
    const image = $.NSImage.alloc.initWithSize($.NSMakeSize(32, 32));
    image.lockFocus;
    source.drawInRectFromRectOperationFraction($.NSMakeRect(0, 0, 32, 32), $.NSZeroRect, $.NSCompositingOperationCopy, 1);
    image.unlockFocus;
    const bitmap = $.NSBitmapImageRep.imageRepWithData(image.TIFFRepresentation);
    return ObjC.unwrap(bitmap.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $()).base64EncodedStringWithOptions(0));
  }
  return '';
}"#;

static PNG_DATA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^data:image/png;base64,[A-Za-z0-9+/]+=*$").expect("valid png data url regex")
});
static SIMULATOR_DEVICE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(/.*\/(?:CoreSimulator/Devices|XCTestDevices)/([0-9A-F]{8}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{4}-[0-9A-F]{12}))(?:/|$)",
    )
    .expect("valid simulator device regex")
});
static SIMULATOR_RUNTIME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"SimRuntime\.([A-Za-z]+)-(\d+(?:-\d+)*)$").expect("valid simulator runtime regex")
});
static AVD_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,128}$").expect("valid avd name regex"));
static LAUNCHD_SIM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\S*\blaunchd_sim\s+(\/.+)$").expect("valid launchd_sim regex"));

fn is_valid_adb_app_serial(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 200
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'@' | b'-'))
}

fn is_valid_adb_model(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn is_valid_bundle_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 255
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

static PS_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d+)\s+(.+)$").expect("valid ps line regex"));
static EMU_BIN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(emulator|qemu-system-[\w-]+)$").expect("valid emu bin regex"));
static AVD_DISPLAYNAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^avd\.ini\.displayname\s*=\s*(.+)$").expect("valid avd displayname regex")
});
static BUNDLE_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?\.app)/").expect("valid bundle path regex"));
static ENDPOINT_PORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.*):(\d+)$").expect("valid endpoint port regex"));

const ATTRIBUTABLE_TCP_STATES: [&str; 6] = [
    "ESTABLISHED",
    "CLOSE_WAIT",
    "FIN_WAIT_1",
    "FIN_WAIT_2",
    "CLOSING",
    "LAST_ACK",
];

/// Parsed CoreSimulator device directory and uppercase UDID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimulatorDeviceDir {
    pub directory: String,
    pub udid: String,
}

/// Online Android device entry parsed for application attribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdbAppDevice {
    pub serial: String,
    pub model: Option<String>,
}

/// Normalized IP endpoint and TCP port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketEndpoint {
    pub host: String,
    pub port: u16,
}

/// Active TCP socket owned by a local process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationSocket {
    pub pid: u32,
    pub command: String,
    pub source: SocketEndpoint,
    pub destination: SocketEndpoint,
}

/// Resolved client application metadata attached to captured flows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplicationInfo {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub pid: u32,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

/// Resolved simulator or Android device identity for relay-originated connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceIdentity {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub platform: String,
}

/// Combined application and device attribution result for a client connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientIdentity {
    pub application: Option<ApplicationInfo>,
    pub device: Option<DeviceIdentity>,
}

/// Resolved application icon data URL for a stored application ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedIcon {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
}

/// Client socket lookup parameters for attribution.
#[derive(Debug, Clone, Default)]
pub struct ClientLookupInput {
    pub client_host: String,
    pub client_port: u16,
    pub proxy_port: Option<u16>,
}

/// Normalize an IP string (stripping `[...]`, unwrapping `::ffff:` IPv4-mapped IPv6).
#[must_use]
pub fn host_address(value: &str) -> Option<String> {
    let trimmed = value
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_lowercase();
    if let Some(rest) = trimmed.strip_prefix("::ffff:")
        && let Ok(v4) = rest.parse::<Ipv4Addr>()
    {
        return Some(v4.to_string());
    }
    if let Some((addr_part, _zone)) = trimmed.split_once('%') {
        if addr_part.parse::<Ipv6Addr>().is_ok() {
            return Some(trimmed);
        }
        return None;
    }
    match trimmed.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => Some(v4.to_string()),
        Ok(IpAddr::V6(v6)) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                Some(v4.to_string())
            } else {
                Some(v6.to_string())
            }
        }
        Err(_) => None,
    }
}

fn port_number(value: &str) -> Option<u16> {
    let n = value.parse::<u16>().ok()?;
    (n > 0).then_some(n)
}

fn parse_endpoint(value: &str) -> Option<SocketEndpoint> {
    let caps = ENDPOINT_PORT_RE.captures(value)?;
    let host = host_address(&caps[1])?;
    let port = port_number(&caps[2])?;
    Some(SocketEndpoint { host, port })
}

fn device_text(value: Option<&str>, limit: usize) -> Option<String> {
    let v = value?.trim();
    if v.is_empty() || v.chars().count() > limit || v.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    Some(v.to_string())
}

fn png_data(data: Option<&str>) -> Option<String> {
    let s = data?;
    if s.len() <= 128 * 1024 && PNG_DATA_RE.is_match(s) {
        Some(s.to_string())
    } else {
        None
    }
}

/// Extract simulator device directory and uppercase UDID from a file/executable path.
#[must_use]
pub fn simulator_device_directory(text: &str) -> Option<SimulatorDeviceDir> {
    let caps = SIMULATOR_DEVICE_RE.captures(text)?;
    let directory = &caps[1];
    if directory.split('/').any(|seg| seg == "..") {
        return None;
    }
    Some(SimulatorDeviceDir {
        directory: directory.to_string(),
        udid: caps[2].to_uppercase(),
    })
}

/// Format a CoreSimulator runtime string such as `com.apple.CoreSimulator.SimRuntime.iOS-18-0` ->
/// `iOS 18.0`.
#[must_use]
pub fn simulator_runtime_name(runtime: &str) -> Option<String> {
    let caps = SIMULATOR_RUNTIME_RE.captures(runtime)?;
    Some(format!("{} {}", &caps[1], caps[2].replace('-', ".")))
}

/// Extract Android emulator AVD name from process command-line arguments (`-avd <name>` or
/// `@<name>`).
#[must_use]
pub fn emulator_avd_name(args: &str) -> Option<String> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    for (idx, token) in tokens.iter().enumerate() {
        let candidate = if *token == "-avd" {
            tokens.get(idx + 1).copied()
        } else {
            token.strip_prefix('@')
        };
        if let Some(name) = candidate
            && AVD_NAME_RE.is_match(name)
            && name != "."
            && name != ".."
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Parse `adb devices -l` output for online (`device`) entries (applications variant).
#[must_use]
pub fn parse_adb_devices(output: &str) -> Vec<AdbAppDevice> {
    let mut devices = Vec::new();
    for line in output.lines().skip(1) {
        let mut parts = line.trim().split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if state != "device" || !is_valid_adb_app_serial(serial) {
            continue;
        }
        let model = parts
            .find_map(|item| item.strip_prefix("model:"))
            .filter(|m| is_valid_adb_model(m))
            .map(|m| m.replace('_', " "));
        devices.push(AdbAppDevice {
            serial: serial.to_string(),
            model,
        });
    }
    devices
}

/// Check if `adb reverse --list` output contains a reverse targeting `tcp:<proxy_port>` on the host
/// side.
#[must_use]
pub fn adb_reverse_targets(output: &str, proxy_port: u16) -> bool {
    let expected = format!("tcp:{proxy_port}");
    output.lines().any(|line| {
        line.trim()
            .split_whitespace()
            .last()
            .is_some_and(|last| last == expected)
    })
}

/// Parse `lsof -nP -iTCP:<port> -FpcfnT` machine-readable output into attributable sockets.
#[must_use]
pub fn parse_application_sockets(output: &str) -> Vec<ApplicationSocket> {
    struct PartialSocket {
        pid: u32,
        command: String,
        source: Option<SocketEndpoint>,
        destination: Option<SocketEndpoint>,
        attributable: bool,
    }

    let mut sockets = Vec::new();
    let mut pid: Option<u32> = None;
    let mut command = String::new();
    let mut current: Option<PartialSocket> = None;

    let flush = |cur: &mut Option<PartialSocket>, out: &mut Vec<ApplicationSocket>| {
        if let Some(s) = cur.take()
            && s.attributable
            && let (Some(source), Some(destination)) = (s.source, s.destination)
        {
            out.push(ApplicationSocket {
                pid: s.pid,
                command: s.command,
                source,
                destination,
            });
        }
    };

    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        let Some(first) = line.as_bytes().first().copied() else {
            continue;
        };
        let field = &line[1..];
        if first == b'p' {
            flush(&mut current, &mut sockets);
            pid = if !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()) {
                field.parse::<u32>().ok()
            } else {
                None
            };
            command.clear();
        } else if first == b'c' {
            command = field.to_string();
        } else if first == b'f' {
            flush(&mut current, &mut sockets);
            current = pid.map(|p| PartialSocket {
                pid: p,
                command: command.clone(),
                source: None,
                destination: None,
                attributable: false,
            });
        } else if first == b'n'
            && let Some(ref mut s) = current
        {
            let parts: Vec<&str> = field.split("->").collect();
            if parts.len() == 2 {
                s.source = parse_endpoint(parts[0]);
                s.destination = parse_endpoint(parts[1]);
            }
        } else if let Some(state) = line.strip_prefix("TST=")
            && let Some(ref mut s) = current
        {
            s.attributable = ATTRIBUTABLE_TCP_STATES.contains(&state);
        }
    }
    flush(&mut current, &mut sockets);
    sockets
}

/// Static `'static`-lifetime boxed future used by [`FileIconProvider`] and
/// [`ApplicationResolverConfig`].
pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// Fallback file icon provider (mirrors Electron's `app.getFileIcon`).
pub trait FileIconProvider: Send + Sync {
    /// Return a `data:image/png;base64,...` icon for the application bundle at `bundle_path`.
    fn file_icon(&self, bundle_path: &str) -> BoxFuture<Option<String>>;
}

/// Parsed macOS or simulator bundle metadata resolved for an application path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleMetadata {
    pub name: String,
    pub bundle_id: Option<String>,
    pub icon: Option<String>,
}

/// Cross-platform backend for resolving local proxy socket owners and bundle metadata.
pub trait ProcessAttributionBackend: Send + Sync {
    /// Return host capabilities supported by this backend.
    fn capabilities(&self) -> HostCapabilities;

    /// Snapshot active TCP sockets connected to `port`.
    fn snapshot_sockets<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        port: u16,
    ) -> crate::runner::BoxFuture<'a, Vec<ApplicationSocket>>;

    /// Resolve executable path or name for `pid`.
    fn process_executable<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<String>>;

    /// Resolve full command-line arguments for `pid`.
    fn process_args<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<String>>;

    /// Resolve parent process ID for `pid`.
    fn process_ppid<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<u32>>;

    /// List running `(pid, command)` pairs for emulator discovery.
    fn list_processes<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
    ) -> crate::runner::BoxFuture<'a, Vec<(u32, String)>>;

    /// Read a key from an Apple plist file.
    fn read_plist_value<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        file: &'a str,
        key: &'a str,
    ) -> crate::runner::BoxFuture<'a, Option<String>>;

    /// Resolve bundle metadata (display name, bundle ID, and icon) for `bundle`.
    fn bundle_info<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        bundle: &'a str,
        file_icon_provider: Option<&'a dyn FileIconProvider>,
    ) -> crate::runner::BoxFuture<'a, BundleMetadata>;
}

/// macOS [`ProcessAttributionBackend`] using `lsof`, `ps`, `PlistBuddy`, and `osascript`.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacOsAttributionBackend;

impl MacOsAttributionBackend {
    async fn run_cmd(runner: &dyn CommandRunner, file: &str, args: &[&str]) -> Option<String> {
        let timeout = Duration::from_millis(if file.ends_with("/lsof") { 5000 } else { 2000 });
        runner::run_optional(runner, file, args, timeout).await
    }
}

impl ProcessAttributionBackend for MacOsAttributionBackend {
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities::for_platform(HostPlatform::MacOs)
    }

    fn snapshot_sockets<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        port: u16,
    ) -> crate::runner::BoxFuture<'a, Vec<ApplicationSocket>> {
        Box::pin(async move {
            let port_arg = format!("-iTCP:{port}");
            Self::run_cmd(runner, "/usr/sbin/lsof", &["-nP", &port_arg, "-FpcfnT"])
                .await
                .as_deref()
                .map(parse_application_sockets)
                .unwrap_or_default()
        })
    }

    fn process_executable<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let pid_str = pid.to_string();
            Self::run_cmd(runner, "/bin/ps", &["-p", &pid_str, "-o", "comm="]).await
        })
    }

    fn process_args<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let pid_str = pid.to_string();
            Self::run_cmd(runner, "/bin/ps", &["-p", &pid_str, "-o", "args="]).await
        })
    }

    fn process_ppid<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<u32>> {
        Box::pin(async move {
            let pid_str = pid.to_string();
            let ppid_str =
                Self::run_cmd(runner, "/bin/ps", &["-p", &pid_str, "-o", "ppid="]).await?;
            ppid_str.trim().parse().ok()
        })
    }

    fn list_processes<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
    ) -> crate::runner::BoxFuture<'a, Vec<(u32, String)>> {
        Box::pin(async move {
            let listing = Self::run_cmd(runner, "/bin/ps", &["-axo", "pid=,comm="])
                .await
                .unwrap_or_default();
            let mut out = Vec::new();
            for line in listing.lines() {
                if let Some(caps) = PS_LINE_RE.captures(line.trim())
                    && let Ok(pid) = caps[1].parse::<u32>()
                {
                    out.push((pid, caps[2].to_string()));
                }
            }
            out
        })
    }

    fn read_plist_value<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        file: &'a str,
        key: &'a str,
    ) -> crate::runner::BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let cmd = format!("Print :{key}");
            let out = Self::run_cmd(runner, "/usr/libexec/PlistBuddy", &["-c", &cmd, file]).await;
            device_text(out.as_deref(), 128)
        })
    }

    fn bundle_info<'a>(
        &'a self,
        runner: &'a dyn CommandRunner,
        bundle: &'a str,
        file_icon_provider: Option<&'a dyn FileIconProvider>,
    ) -> crate::runner::BoxFuture<'a, BundleMetadata> {
        Box::pin(async move {
            let simulator = bundle.contains("/CoreSimulator/");
            let plist = Path::new(bundle)
                .join(if simulator {
                    "Info.plist"
                } else {
                    "Contents/Info.plist"
                })
                .to_string_lossy()
                .into_owned();
            let icon_key = if simulator {
                "CFBundleIcons:CFBundlePrimaryIcon:CFBundleIconFiles:0"
            } else {
                "CFBundleIconFile"
            };

            let icon_print = format!("Print :{icon_key}");
            let args_display = ["-c", "Print :CFBundleDisplayName", &plist];
            let args_name = ["-c", "Print :CFBundleName", &plist];
            let args_id = ["-c", "Print :CFBundleIdentifier", &plist];
            let args_icon = ["-c", &icon_print, &plist];
            let (display_name, bundle_name, bundle_id_raw, icon_file) = tokio::join!(
                Self::run_cmd(runner, "/usr/libexec/PlistBuddy", &args_display),
                Self::run_cmd(runner, "/usr/libexec/PlistBuddy", &args_name),
                Self::run_cmd(runner, "/usr/libexec/PlistBuddy", &args_id),
                Self::run_cmd(runner, "/usr/libexec/PlistBuddy", &args_icon),
            );

            let name = display_name
                .filter(|s| !s.is_empty())
                .or_else(|| bundle_name.filter(|s| !s.is_empty()))
                .unwrap_or_else(|| bundle_basename(bundle));
            let bundle_id = bundle_id_raw.filter(|id| is_valid_bundle_id(id));
            let mut icon: Option<String> = None;

            if let Some(ref ic) = icon_file
                && is_valid_icon_filename(ic)
            {
                let files: Vec<String> = if simulator {
                    let stem = strip_png_ext(ic);
                    vec![
                        ic.clone(),
                        format!("{stem}@2x.png"),
                        format!("{stem}@3x.png"),
                        format!("{stem}.png"),
                    ]
                } else {
                    vec![ic.clone(), format!("{ic}.icns")]
                };
                let dir = if simulator {
                    PathBuf::from(bundle)
                } else {
                    Path::new(bundle).join("Contents/Resources")
                };
                let full_paths: Vec<String> = files
                    .into_iter()
                    .map(|f| dir.join(f).to_string_lossy().into_owned())
                    .collect();
                let mut args = vec!["-l", "JavaScript", "-e", RENDER_ICON_JXA];
                for p in &full_paths {
                    args.push(p.as_str());
                }
                if let Some(rendered) = Self::run_cmd(runner, "/usr/bin/osascript", &args).await
                    && !rendered.is_empty()
                {
                    icon = png_data(Some(&format!("data:image/png;base64,{rendered}")));
                }
            }

            if icon.is_none()
                && let Some(provider) = file_icon_provider
                && let Ok(Some(data)) =
                    tokio::time::timeout(Duration::from_millis(200), provider.file_icon(bundle))
                        .await
            {
                icon = png_data(Some(&data));
            }

            BundleMetadata {
                name,
                bundle_id,
                icon,
            }
        })
    }
}

/// No-op [`ProcessAttributionBackend`] for platforms without process attribution support.
#[derive(Debug, Clone, Copy)]
pub struct NoopAttributionBackend {
    platform: HostPlatform,
}

impl NoopAttributionBackend {
    /// Construct a no-op backend reporting capabilities for `platform`.
    #[must_use]
    pub fn new(platform: HostPlatform) -> Self {
        Self { platform }
    }
}

impl ProcessAttributionBackend for NoopAttributionBackend {
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities::for_platform(self.platform)
    }

    fn snapshot_sockets<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
        _port: u16,
    ) -> crate::runner::BoxFuture<'a, Vec<ApplicationSocket>> {
        Box::pin(async { Vec::new() })
    }

    fn process_executable<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
        _pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn process_args<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
        _pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn process_ppid<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
        _pid: u32,
    ) -> crate::runner::BoxFuture<'a, Option<u32>> {
        Box::pin(async { None })
    }

    fn list_processes<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
    ) -> crate::runner::BoxFuture<'a, Vec<(u32, String)>> {
        Box::pin(async { Vec::new() })
    }

    fn read_plist_value<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
        _file: &'a str,
        _key: &'a str,
    ) -> crate::runner::BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }

    fn bundle_info<'a>(
        &'a self,
        _runner: &'a dyn CommandRunner,
        bundle: &'a str,
        _file_icon_provider: Option<&'a dyn FileIconProvider>,
    ) -> crate::runner::BoxFuture<'a, BundleMetadata> {
        let name = bundle_basename(bundle);
        Box::pin(async move {
            BundleMetadata {
                name,
                bundle_id: None,
                icon: None,
            }
        })
    }
}

/// Select the default [`ProcessAttributionBackend`] for `platform`.
#[must_use]
pub fn default_attribution_backend(platform: &str) -> Arc<dyn ProcessAttributionBackend> {
    match HostPlatform::from_os_str(platform) {
        HostPlatform::MacOs => Arc::new(MacOsAttributionBackend),
        other => Arc::new(NoopAttributionBackend::new(other)),
    }
}

/// Configuration for [`ApplicationResolver`].
pub struct ApplicationResolverConfig {
    pub proxy_port: u16,
    pub platform: String,
    pub runner: Arc<dyn CommandRunner>,
    pub get_interface_addresses: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    pub file_icon_provider: Option<Arc<dyn FileIconProvider>>,
    pub find_adb: Arc<dyn Fn() -> BoxFuture<Option<String>> + Send + Sync>,
    pub read_file: Arc<dyn Fn(PathBuf) -> BoxFuture<Result<String, std::io::Error>> + Send + Sync>,
    pub environment: HashMap<String, String>,
    pub home: PathBuf,
    pub now_ms: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub resolve_timeout: Duration,
    /// In-process socket scanner tried before `lsof`. `None` uses only the backend scan.
    pub socket_source: Option<Arc<dyn SocketOwnerSource>>,
}

impl fmt::Debug for ApplicationResolverConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApplicationResolverConfig")
            .field("proxy_port", &self.proxy_port)
            .field("platform", &self.platform)
            .field("home", &self.home)
            .field("resolve_timeout", &self.resolve_timeout)
            .field("has_file_icon_provider", &self.file_icon_provider.is_some())
            .field("has_socket_source", &self.socket_source.is_some())
            .finish()
    }
}

impl ApplicationResolverConfig {
    /// Construct a default configuration targeting the current host OS.
    #[must_use]
    pub fn with_defaults(proxy_port: u16, runner: Arc<dyn CommandRunner>) -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let env: HashMap<String, String> = std::env::vars().collect();
        let runner_for_adb = Arc::clone(&runner);
        Self {
            proxy_port,
            platform: std::env::consts::OS.to_string(),
            runner,
            get_interface_addresses: Arc::new(Vec::new),
            file_icon_provider: None,
            find_adb: Arc::new(move || {
                let r = Arc::clone(&runner_for_adb);
                Box::pin(async move { devices::find_adb(&*r).await })
            }),
            read_file: Arc::new(|path| Box::pin(tokio::fs::read_to_string(path))),
            environment: env,
            home,
            now_ms: Arc::new(|| chrono::Utc::now().timestamp_millis()),
            resolve_timeout: Duration::from_secs(10),
            socket_source: None,
        }
    }
}

/// Generic shared async cache slot allowing concurrent callers to await one in-flight computation.
struct SharedSlot<T: Clone> {
    time_ms: i64,
    pending: bool,
    cancelled: bool,
    tx: watch::Sender<Option<Option<T>>>,
    rx: watch::Receiver<Option<Option<T>>>,
}

impl<T: Clone> SharedSlot<T> {
    fn new_pending(time_ms: i64) -> Arc<Mutex<Self>> {
        let (tx, rx) = watch::channel(None);
        Arc::new(Mutex::new(Self {
            time_ms,
            pending: true,
            cancelled: false,
            tx,
            rx,
        }))
    }

    fn finish(&mut self, value: T, time_ms: i64) {
        self.pending = false;
        self.cancelled = false;
        self.time_ms = time_ms;
        let _ = self.tx.send(Some(Some(value)));
    }

    fn abort(&mut self) {
        if self.pending {
            self.pending = false;
            self.cancelled = true;
            let _ = self.tx.send(Some(None));
        }
    }
}

/// RAII drop guard ensuring cancelled or timed-out owner futures wake concurrent waiters
/// instead of leaving a [`SharedSlot`] permanently `pending`.
struct SlotOwnerGuard<T: Clone> {
    slot: Arc<Mutex<SharedSlot<T>>>,
    completed: bool,
}

impl<T: Clone> SlotOwnerGuard<T> {
    fn new(slot: Arc<Mutex<SharedSlot<T>>>) -> Self {
        Self {
            slot,
            completed: false,
        }
    }

    fn finish(mut self, value: T, time_ms: i64) {
        self.completed = true;
        self.slot.lock().finish(value, time_ms);
    }
}

impl<T: Clone> Drop for SlotOwnerGuard<T> {
    fn drop(&mut self) {
        if !self.completed {
            self.slot.lock().abort();
        }
    }
}

struct LruMap<T: Clone> {
    order: VecDeque<String>,
    entries: HashMap<String, Arc<Mutex<SharedSlot<T>>>>,
    limit: usize,
}

impl<T: Clone> LruMap<T> {
    fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            limit,
        }
    }

    fn remember(&mut self, key: String, slot: Arc<Mutex<SharedSlot<T>>>) {
        self.order.retain(|k| k != &key);
        self.order.push_back(key.clone());
        self.entries.insert(key, slot);
        while self.entries.len() > self.limit {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn get(&self, key: &str) -> Option<Arc<Mutex<SharedSlot<T>>>> {
        self.entries.get(key).cloned()
    }

    fn remove(&mut self, key: &str) {
        self.order.retain(|k| k != key);
        self.entries.remove(key);
    }
}

struct StringLru {
    order: VecDeque<String>,
    entries: HashMap<String, String>,
    limit: usize,
}

impl StringLru {
    fn new(limit: usize) -> Self {
        Self {
            order: VecDeque::new(),
            entries: HashMap::new(),
            limit,
        }
    }

    fn remember(&mut self, key: String, value: String) {
        self.order.retain(|k| k != &key);
        self.order.push_back(key.clone());
        self.entries.insert(key, value);
        while self.entries.len() > self.limit {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn get(&self, key: &str) -> Option<String> {
        self.entries.get(key).cloned()
    }
}

#[derive(Clone)]
struct SnapshotEntry {
    sockets: Vec<ApplicationSocket>,
    processes: Arc<Mutex<HashMap<u32, Arc<Mutex<SharedSlot<ClientIdentity>>>>>>,
}

/// Resolves macOS applications, iOS simulators, and Android emulators/devices owning proxy
/// sockets.
pub struct ApplicationResolver {
    cfg: ApplicationResolverConfig,
    backend: Arc<dyn ProcessAttributionBackend>,
    snapshots: Mutex<LruMap<SnapshotEntry>>,
    bundles: Mutex<LruMap<BundleMetadata>>,
    simulator_bundles: Mutex<StringLru>,
    devices: Mutex<LruMap<Option<DeviceIdentity>>>,
    /// Identities found by the native scan, keyed by owner PID and proxy port.
    identities: Mutex<LruMap<ClientIdentity>>,
    /// Most recent socket owners first; scanned before a full process scan.
    owner_hints: Mutex<VecDeque<u32>>,
}

/// Number of recent socket owner PIDs checked before scanning every process.
const OWNER_HINT_LIMIT: usize = 16;
/// How long a native-scan identity is reused for the same owner PID.
const IDENTITY_TTL_MS: i64 = 5_000;

impl fmt::Debug for ApplicationResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApplicationResolver")
            .field("cfg", &self.cfg)
            .field("capabilities", &self.backend.capabilities())
            .finish()
    }
}

impl ApplicationResolver {
    /// Construct an [`ApplicationResolver`] using the default backend for `cfg.platform`.
    #[must_use]
    pub fn new(cfg: ApplicationResolverConfig) -> Self {
        let backend = default_attribution_backend(&cfg.platform);
        Self::with_backend(cfg, backend)
    }

    /// Construct an [`ApplicationResolver`] with an explicit [`ProcessAttributionBackend`].
    #[must_use]
    pub fn with_backend(
        cfg: ApplicationResolverConfig,
        backend: Arc<dyn ProcessAttributionBackend>,
    ) -> Self {
        Self {
            cfg,
            backend,
            snapshots: Mutex::new(LruMap::new(4)),
            bundles: Mutex::new(LruMap::new(128)),
            simulator_bundles: Mutex::new(StringLru::new(128)),
            devices: Mutex::new(LruMap::new(64)),
            identities: Mutex::new(LruMap::new(64)),
            owner_hints: Mutex::new(VecDeque::new()),
        }
    }

    /// Return host capabilities reported by the active attribution backend.
    #[must_use]
    pub fn capabilities(&self) -> HostCapabilities {
        self.backend.capabilities()
    }

    async fn run_cmd(&self, file: &str, args: &[&str]) -> Option<String> {
        let timeout = Duration::from_millis(if file.ends_with("/lsof") { 5000 } else { 2000 });
        runner::run_optional(&*self.cfg.runner, file, args, timeout).await
    }

    fn is_local(&self, host: &str) -> bool {
        if host == "::1" || host.starts_with("127.") {
            return true;
        }
        (self.cfg.get_interface_addresses)()
            .iter()
            .filter_map(|addr| host_address(addr))
            .any(|addr| addr == host)
    }

    /// Return true if `host` refers to loopback or one of the host's local network addresses.
    #[must_use]
    pub fn is_local_host(&self, host: &str) -> bool {
        host_address(host).is_some_and(|h| self.is_local(&h))
    }

    async fn wait_slot<T: Clone>(slot: Arc<Mutex<SharedSlot<T>>>) -> Option<T> {
        let mut rx = {
            let guard = slot.lock();
            if let Some(ref outcome) = *guard.rx.borrow() {
                return outcome.clone();
            }
            guard.rx.clone()
        };
        let _ = rx.wait_for(|v| v.is_some()).await;
        rx.borrow().clone().flatten()
    }

    async fn snapshot(
        &self,
        port: u16,
        missed: Option<&Arc<Mutex<SharedSlot<SnapshotEntry>>>>,
    ) -> (SnapshotEntry, Option<Arc<Mutex<SharedSlot<SnapshotEntry>>>>) {
        let key = port.to_string();
        let now = (self.cfg.now_ms)();

        enum Action {
            Wait(Arc<Mutex<SharedSlot<SnapshotEntry>>>),
            Compute(Arc<Mutex<SharedSlot<SnapshotEntry>>>),
        }

        let action = {
            let mut map = self.snapshots.lock();
            if let Some(existing) = map.get(&key) {
                let guard = existing.lock();
                let reusable = match missed {
                    Some(previous) => !Arc::ptr_eq(previous, &existing),
                    None => guard.pending || now - guard.time_ms < 200,
                };
                if !guard.cancelled && reusable {
                    Action::Wait(Arc::clone(&existing))
                } else {
                    drop(guard);
                    let slot = SharedSlot::new_pending(now);
                    map.remember(key, Arc::clone(&slot));
                    Action::Compute(slot)
                }
            } else {
                let slot = SharedSlot::new_pending(now);
                map.remember(key, Arc::clone(&slot));
                Action::Compute(slot)
            }
        };

        match action {
            Action::Wait(slot) => {
                let entry =
                    Self::wait_slot(Arc::clone(&slot))
                        .await
                        .unwrap_or_else(|| SnapshotEntry {
                            sockets: Vec::new(),
                            processes: Arc::new(Mutex::new(HashMap::new())),
                        });
                (entry, Some(slot))
            }
            Action::Compute(slot) => {
                let owner_guard = SlotOwnerGuard::new(slot);
                let sockets = self.backend.snapshot_sockets(&*self.cfg.runner, port).await;
                let entry = SnapshotEntry {
                    sockets,
                    processes: Arc::new(Mutex::new(HashMap::new())),
                };
                owner_guard.finish(entry.clone(), (self.cfg.now_ms)());
                (entry, None)
            }
        }
    }

    async fn bundle_info(&self, bundle: &str) -> BundleMetadata {
        let now = (self.cfg.now_ms)();
        enum Action {
            Wait(Arc<Mutex<SharedSlot<BundleMetadata>>>),
            Compute(Arc<Mutex<SharedSlot<BundleMetadata>>>),
        }
        let action = {
            let mut map = self.bundles.lock();
            if let Some(existing) = map.get(bundle) {
                let guard = existing.lock();
                if !guard.cancelled && (guard.pending || now - guard.time_ms < 300_000) {
                    Action::Wait(Arc::clone(&existing))
                } else {
                    drop(guard);
                    let slot = SharedSlot::new_pending(now);
                    map.remember(bundle.to_string(), Arc::clone(&slot));
                    Action::Compute(slot)
                }
            } else {
                let slot = SharedSlot::new_pending(now);
                map.remember(bundle.to_string(), Arc::clone(&slot));
                Action::Compute(slot)
            }
        };
        let slot = match action {
            Action::Wait(existing) => {
                return Self::wait_slot(existing).await.unwrap_or(BundleMetadata {
                    name: bundle_basename(bundle),
                    bundle_id: None,
                    icon: None,
                });
            }
            Action::Compute(s) => s,
        };

        let owner_guard = SlotOwnerGuard::new(slot);
        let data = self
            .backend
            .bundle_info(
                &*self.cfg.runner,
                bundle,
                self.cfg.file_icon_provider.as_deref(),
            )
            .await;
        owner_guard.finish(data.clone(), now);
        data
    }

    async fn cached_device<F, Fut>(
        &self,
        key: &str,
        ttl_ms: i64,
        compute: F,
    ) -> Option<DeviceIdentity>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Option<DeviceIdentity>>,
    {
        let now = (self.cfg.now_ms)();
        enum Action {
            Wait(Arc<Mutex<SharedSlot<Option<DeviceIdentity>>>>),
            Compute(Arc<Mutex<SharedSlot<Option<DeviceIdentity>>>>),
        }
        let action = {
            let mut map = self.devices.lock();
            if let Some(existing) = map.get(key) {
                let guard = existing.lock();
                if !guard.cancelled && (guard.pending || now - guard.time_ms < ttl_ms) {
                    Action::Wait(Arc::clone(&existing))
                } else {
                    drop(guard);
                    let slot = SharedSlot::new_pending(now);
                    map.remember(key.to_string(), Arc::clone(&slot));
                    Action::Compute(slot)
                }
            } else {
                let slot = SharedSlot::new_pending(now);
                map.remember(key.to_string(), Arc::clone(&slot));
                Action::Compute(slot)
            }
        };
        let slot = match action {
            Action::Wait(existing) => return Self::wait_slot(existing).await.flatten(),
            Action::Compute(s) => s,
        };

        let owner_guard = SlotOwnerGuard::new(slot);
        let result = compute().await;
        owner_guard.finish(result.clone(), now);
        result
    }

    async fn simulator_device(&self, found: &SimulatorDeviceDir) -> Option<DeviceIdentity> {
        let key = format!("simulator:{}", found.directory);
        self.cached_device(&key, 300_000, || async {
            let plist = Path::new(&found.directory)
                .join("device.plist")
                .to_string_lossy()
                .into_owned();
            let (name, runtime) = tokio::join!(
                self.backend
                    .read_plist_value(&*self.cfg.runner, &plist, "name"),
                self.backend
                    .read_plist_value(&*self.cfg.runner, &plist, "runtime")
            );
            let version = runtime.as_deref().and_then(simulator_runtime_name);
            let label = match (name, version) {
                (Some(n), Some(v)) => format!("{n} ({v})"),
                (Some(n), None) => n,
                (None, Some(v)) => format!("{v} Simulator"),
                (None, None) => "iOS Simulator".to_string(),
            };
            Some(DeviceIdentity {
                id: format!("ios-simulator:{}", found.udid),
                name: label.chars().take(128).collect(),
                kind: "iosSimulator".to_string(),
                platform: "ios".to_string(),
            })
        })
        .await
    }

    async fn simulator_ancestor(&self, pid: u32) -> Option<SimulatorDeviceDir> {
        let mut current = pid;
        for _ in 0..3 {
            let parent = self
                .backend
                .process_ppid(&*self.cfg.runner, current)
                .await?;
            if parent <= 1 {
                return None;
            }
            let args = self.backend.process_args(&*self.cfg.runner, parent).await;
            if let Some(args_text) = args
                && let Some(caps) = LAUNCHD_SIM_RE.captures(&args_text)
            {
                return simulator_device_directory(&caps[1]);
            }
            current = parent;
        }
        None
    }

    async fn avd_display_name(&self, avd: &str) -> String {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(v) = self.cfg.environment.get("ANDROID_AVD_HOME") {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                roots.push(p);
            }
        }
        if let Some(v) = self.cfg.environment.get("ANDROID_USER_HOME") {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                roots.push(p.join("avd"));
            }
        }
        if self.cfg.home.is_absolute() {
            roots.push(self.cfg.home.join(".android/avd"));
        }

        for root in roots {
            let cfg_path = root.join(format!("{avd}.avd")).join("config.ini");
            if let Ok(text) = (self.cfg.read_file)(cfg_path).await
                && let Some(caps) = AVD_DISPLAYNAME_RE.captures(&text)
                && let Some(name) = device_text(Some(&caps[1]), 128)
            {
                return name;
            }
        }
        avd.replace('_', " ")
    }

    async fn emulator_device(&self, avd: &str) -> Option<DeviceIdentity> {
        let key = format!("avd:{avd}");
        self.cached_device(&key, 300_000, || async {
            let name = self.avd_display_name(avd).await;
            Some(DeviceIdentity {
                id: format!("android-emulator:{avd}"),
                name: name.chars().take(128).collect(),
                kind: "androidEmulator".to_string(),
                platform: "android".to_string(),
            })
        })
        .await
    }

    fn emulator_unknown() -> DeviceIdentity {
        DeviceIdentity {
            id: "android-emulator:unknown".to_string(),
            name: "Android Emulator".to_string(),
            kind: "androidEmulator".to_string(),
            platform: "android".to_string(),
        }
    }

    async fn running_emulator(&self) -> Option<DeviceIdentity> {
        self.cached_device("netsim", 3000, || async {
            let processes = self.backend.list_processes(&*self.cfg.runner).await;
            let pids: Vec<u32> = processes
                .into_iter()
                .filter_map(|(pid, comm)| {
                    let base = Path::new(&comm).file_name()?.to_str()?;
                    EMU_BIN_RE.is_match(base).then_some(pid)
                })
                .take(8)
                .collect();
            let mut avds = HashSet::new();
            for pid in pids {
                if let Some(args) = self.backend.process_args(&*self.cfg.runner, pid).await
                    && let Some(avd) = emulator_avd_name(&args)
                {
                    avds.insert(avd);
                }
            }
            if avds.len() == 1
                && let Some(avd) = avds.into_iter().next()
            {
                self.emulator_device(&avd).await
            } else {
                Some(Self::emulator_unknown())
            }
        })
        .await
    }

    fn adb_fallback() -> DeviceIdentity {
        DeviceIdentity {
            id: "android-device:adb".to_string(),
            name: "Android (adb reverse)".to_string(),
            kind: "androidDevice".to_string(),
            platform: "android".to_string(),
        }
    }

    async fn adb_device(&self, port: u16) -> Option<DeviceIdentity> {
        let key = format!("adb:{port}");
        self.cached_device(&key, 3000, || async {
            let Some(adb) = (self.cfg.find_adb)().await else {
                return Some(Self::adb_fallback());
            };
            if !Path::new(&adb).is_absolute() {
                return Some(Self::adb_fallback());
            }
            let listing = self
                .run_cmd(&adb, &["devices", "-l"])
                .await
                .unwrap_or_default();
            let online = parse_adb_devices(&listing);
            let mut reversed = Vec::new();
            for device in online.into_iter().take(16) {
                let rev = self
                    .run_cmd(&adb, &["-s", &device.serial, "reverse", "--list"])
                    .await
                    .unwrap_or_default();
                if adb_reverse_targets(&rev, port) {
                    reversed.push(device);
                }
            }
            if reversed.len() != 1 {
                return Some(Self::adb_fallback());
            }
            let chosen = &reversed[0];
            if chosen.serial.starts_with("emulator-")
                && let Some(avd_raw) = self
                    .run_cmd(&adb, &["-s", &chosen.serial, "emu", "avd", "name"])
                    .await
                && let Some(avd) = avd_raw.lines().next().map(str::trim)
                && AVD_NAME_RE.is_match(avd)
            {
                return self.emulator_device(avd).await;
            }
            let name = chosen
                .model
                .as_deref()
                .unwrap_or(&chosen.serial)
                .chars()
                .take(128)
                .collect();
            Some(DeviceIdentity {
                id: format!("android-device:{}", chosen.serial),
                name,
                kind: "androidDevice".to_string(),
                platform: "android".to_string(),
            })
        })
        .await
    }

    async fn identify(&self, socket: &ApplicationSocket) -> ClientIdentity {
        let Some(executable) = self
            .backend
            .process_executable(&*self.cfg.runner, socket.pid)
            .await
        else {
            return ClientIdentity {
                application: None,
                device: None,
            };
        };
        if executable.is_empty()
            || executable.contains('\n')
            || (!Path::new(&executable).is_absolute() && executable.contains('/'))
        {
            return ClientIdentity {
                application: None,
                device: None,
            };
        }
        let base = Path::new(&executable)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&executable)
            .to_string();

        if EMU_BIN_RE.is_match(&base) {
            let avd = self
                .backend
                .process_args(&*self.cfg.runner, socket.pid)
                .await
                .and_then(|a| emulator_avd_name(&a));
            let device = match avd {
                Some(name) => self.emulator_device(&name).await,
                None => Some(Self::emulator_unknown()),
            };
            return ClientIdentity {
                application: None,
                device,
            };
        }
        if base == "netsimd" {
            return ClientIdentity {
                application: None,
                device: self.running_emulator().await,
            };
        }
        if base == "adb" {
            let device = if socket.destination.port > 0 {
                self.adb_device(socket.destination.port).await
            } else {
                Some(Self::adb_fallback())
            };
            return ClientIdentity {
                application: None,
                device,
            };
        }

        let simulator = executable.contains("/CoreSimulator/");
        let found = if simulator {
            match simulator_device_directory(&executable) {
                Some(dir) => Some(dir),
                None => self.simulator_ancestor(socket.pid).await,
            }
        } else {
            None
        };
        let device = if let Some(ref f) = found {
            self.simulator_device(f).await
        } else if simulator {
            Some(DeviceIdentity {
                id: "ios-simulator:unknown".to_string(),
                name: "iOS Simulator".to_string(),
                kind: "iosSimulator".to_string(),
                platform: "ios".to_string(),
            })
        } else {
            None
        };

        if let Some(caps) = BUNDLE_PATH_RE.captures(&executable) {
            let bundle = &caps[1];
            let info = self.bundle_info(bundle).await;
            let id = match (simulator, info.bundle_id.as_deref()) {
                (true, Some(bundle_id)) => {
                    let stable_id = format!("app:ios-simulator:{bundle_id}");
                    self.simulator_bundles
                        .lock()
                        .remember(stable_id.clone(), bundle.to_string());
                    stable_id
                }
                (true, None) => {
                    // Retry a missing identifier on the next socket snapshot.
                    self.bundles.lock().remove(bundle);
                    format!("app:{bundle}")
                }
                (false, _) => format!("app:{bundle}"),
            };
            return ClientIdentity {
                application: Some(ApplicationInfo {
                    id,
                    name: info.name,
                    bundle_id: info.bundle_id,
                    icon: info.icon,
                    pid: socket.pid,
                    kind: "application".to_string(),
                    platform: Some(if simulator { "iosSimulator" } else { "mac" }.to_string()),
                }),
                device,
            };
        }

        ClientIdentity {
            application: Some(ApplicationInfo {
                id: format!("process:{executable}"),
                name: base,
                bundle_id: None,
                icon: None,
                pid: socket.pid,
                kind: "process".to_string(),
                platform: None,
            }),
            device,
        }
    }

    async fn lookup(&self, input: &ClientLookupInput) -> Option<ClientIdentity> {
        let host = host_address(&input.client_host)?;
        let source_port = (input.client_port > 0).then_some(input.client_port)?;
        let port = input.proxy_port.unwrap_or(self.cfg.proxy_port);
        if !self.backend.capabilities().process_attribution || port == 0 || !self.is_local(&host) {
            return None;
        }

        if let Some(source) = self.cfg.socket_source.as_deref()
            && let Some(identity) = self.native_lookup(source, &host, source_port, port).await
        {
            return Some(identity);
        }

        let (mut current, shared) = self.snapshot(port, None).await;
        let find_matches = |sockets: &[ApplicationSocket]| -> Vec<ApplicationSocket> {
            sockets
                .iter()
                .filter(|s| {
                    s.source.host == host
                        && s.source.port == source_port
                        && s.destination.port == port
                        && self.is_local(&s.destination.host)
                })
                .cloned()
                .collect()
        };
        let mut matches = find_matches(&current.sockets);
        // A shared scan, including one still running, may have started before this
        // connection appeared. Never retry against the same snapshot.
        if matches.is_empty()
            && let Some(missed) = &shared
        {
            let (refreshed, _) = self.snapshot(port, Some(missed)).await;
            current = refreshed;
            matches = find_matches(&current.sockets);
        }
        let pids: HashSet<u32> = matches.iter().map(|s| s.pid).collect();
        if pids.len() != 1 {
            tracing::debug!(
                owners = pids.len(),
                "could not determine a unique client socket owner"
            );
            return None;
        }
        let socket = &matches[0];

        let (proc_slot, is_owner) = {
            let mut procs = current.processes.lock();
            if let Some(existing) = procs.get(&socket.pid)
                && !existing.lock().cancelled
            {
                (Arc::clone(existing), false)
            } else {
                let slot = SharedSlot::new_pending(0);
                procs.insert(socket.pid, Arc::clone(&slot));
                (slot, true)
            }
        };

        if is_owner {
            let owner_guard = SlotOwnerGuard::new(proc_slot);
            let ident = self.identify(socket).await;
            owner_guard.finish(ident.clone(), 0);
            Some(ident)
        } else {
            Self::wait_slot(proc_slot).await
        }
    }

    /// Find the client socket owner with the in-process scanner. Recent owners are checked
    /// first, so a connection that closes within milliseconds is still found. Returns `None`
    /// when the scan finds no unique owner; the caller then falls back to the backend scan.
    async fn native_lookup(
        &self,
        source: &dyn SocketOwnerSource,
        host: &str,
        source_port: u16,
        port: u16,
    ) -> Option<ClientIdentity> {
        let find_owner = |sockets: Vec<ApplicationSocket>| -> Option<ApplicationSocket> {
            let matches: Vec<ApplicationSocket> = sockets
                .into_iter()
                .filter(|s| {
                    s.source.host == host
                        && s.source.port == source_port
                        && s.destination.port == port
                        && self.is_local(&s.destination.host)
                })
                .collect();
            let pids: HashSet<u32> = matches.iter().map(|s| s.pid).collect();
            if pids.len() == 1 {
                matches.into_iter().next()
            } else {
                None
            }
        };

        let hints: Vec<u32> = self.owner_hints.lock().iter().copied().collect();
        let mut owner = None;
        if !hints.is_empty() {
            owner = source.sockets(port, Some(&hints)).and_then(find_owner);
        }
        if owner.is_none() {
            owner = source.sockets(port, None).and_then(find_owner);
        }
        let socket = owner?;
        {
            let mut recent = self.owner_hints.lock();
            recent.retain(|pid| *pid != socket.pid);
            recent.push_front(socket.pid);
            recent.truncate(OWNER_HINT_LIMIT);
        }
        self.cached_identity(&socket).await
    }

    async fn cached_identity(&self, socket: &ApplicationSocket) -> Option<ClientIdentity> {
        let key = format!("{}:{}", socket.pid, socket.destination.port);
        let now = (self.cfg.now_ms)();
        let (slot, is_owner) = {
            let mut map = self.identities.lock();
            let reusable = map.get(&key).filter(|existing| {
                let guard = existing.lock();
                !guard.cancelled && (guard.pending || now - guard.time_ms < IDENTITY_TTL_MS)
            });
            match reusable {
                Some(existing) => (existing, false),
                None => {
                    let slot = SharedSlot::new_pending(now);
                    map.remember(key, Arc::clone(&slot));
                    (slot, true)
                }
            }
        };
        if is_owner {
            let owner_guard = SlotOwnerGuard::new(slot);
            let identity = self.identify(socket).await;
            owner_guard.finish(identity.clone(), (self.cfg.now_ms)());
            Some(identity)
        } else {
            Self::wait_slot(slot).await
        }
    }

    /// Resolve the local application and/or device owning the client socket, bounded by
    /// `resolve_timeout`.
    pub async fn resolve_client(&self, input: ClientLookupInput) -> ClientIdentity {
        let fallback = ClientIdentity {
            application: None,
            device: None,
        };
        match tokio::time::timeout(self.cfg.resolve_timeout, self.lookup(&input)).await {
            Ok(Some(res)) => res,
            Ok(None) => fallback,
            Err(_) => {
                tracing::debug!("client attribution timed out");
                fallback
            }
        }
    }

    /// Convenience wrapper returning only [`ApplicationInfo`] from [`Self::resolve_client`].
    pub async fn resolve(&self, input: ClientLookupInput) -> Option<ApplicationInfo> {
        self.resolve_client(input).await.application
    }

    /// Resolve the icon for a previously recorded `app:/.../*.app` or `app:ios-simulator:<bundle>`
    /// application ID.
    pub async fn resolve_icon(&self, id: &str) -> Option<ResolvedIcon> {
        if !self.backend.capabilities().process_attribution
            || id.len() > 4096
            || !id.starts_with("app:")
        {
            return None;
        }
        let bundle = if id.starts_with("app:ios-simulator:") {
            self.simulator_bundles.lock().get(id)?
        } else {
            id[4..].to_string()
        };
        if !bundle.ends_with(".app") || !is_clean_absolute_path(&bundle) {
            return None;
        }
        match tokio::time::timeout(self.cfg.resolve_timeout, self.bundle_info(&bundle)).await {
            Ok(info) => Some(ResolvedIcon {
                id: id.to_string(),
                icon: info.icon,
            }),
            Err(_) => None,
        }
    }
}

fn bundle_basename(bundle: &str) -> String {
    Path::new(bundle)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("App")
        .to_string()
}

fn is_valid_icon_filename(icon_file: &str) -> bool {
    if icon_file.is_empty()
        || icon_file.len() > 255
        || icon_file == "."
        || icon_file == ".."
        || icon_file
            .bytes()
            .any(|b| matches!(b, b'/' | b'\\' | b'\r' | b'\n' | 0))
    {
        return false;
    }
    match Path::new(icon_file).extension().and_then(|e| e.to_str()) {
        None => true,
        Some(ext) => ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("icns"),
    }
}

fn strip_png_ext(name: &str) -> &str {
    let bytes = name.as_bytes();
    if bytes.len() >= 4 && bytes[bytes.len() - 4..].eq_ignore_ascii_case(b".png") {
        // ".png" is 4 ASCII bytes, so `name.len() - 4` is always a UTF-8 char boundary.
        &name[..name.len() - 4]
    } else {
        name
    }
}

fn is_clean_absolute_path(raw: &str) -> bool {
    if raw.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) || raw.contains("//") {
        return false;
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return false;
    }
    if raw.len() > 1 && raw.ends_with('/') {
        return false;
    }
    !path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
}
