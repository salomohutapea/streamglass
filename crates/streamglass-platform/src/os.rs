//! Cross-platform host OS detection, capabilities, data directories, and file permissions.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::runner::PlatformError;

/// Supported host operating system classifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    MacOs,
    Linux,
    Windows,
    Other,
}

impl HostPlatform {
    /// Detect the host platform at compile time.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }

    /// Return the canonical lowercase OS identifier (matching `std::env::consts::OS`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Other => "other",
        }
    }

    /// Parse an OS identifier string, accepting both Rust (`"macos"`) and Node (`"darwin"`) names.
    #[must_use]
    pub fn from_os_str(platform: &str) -> Self {
        match platform {
            "macos" | "darwin" => Self::MacOs,
            "linux" => Self::Linux,
            "windows" => Self::Windows,
            _ => Self::Other,
        }
    }
}

impl fmt::Display for HostPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Feature capabilities available on a given [`HostPlatform`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCapabilities {
    pub system_proxy_setup: bool,
    pub keychain_ca_trust: bool,
    pub ios_simulators: bool,
    pub process_attribution: bool,
    pub power_wake_events: bool,
    pub android_adb: bool,
}

impl HostCapabilities {
    /// Return the static capability matrix for `platform`.
    #[must_use]
    pub const fn for_platform(platform: HostPlatform) -> Self {
        match platform {
            HostPlatform::MacOs => Self {
                system_proxy_setup: true,
                keychain_ca_trust: true,
                ios_simulators: true,
                process_attribution: true,
                power_wake_events: true,
                android_adb: true,
            },
            HostPlatform::Linux | HostPlatform::Windows => Self {
                system_proxy_setup: false,
                keychain_ca_trust: false,
                ios_simulators: false,
                process_attribution: false,
                power_wake_events: false,
                android_adb: true,
            },
            HostPlatform::Other => Self {
                system_proxy_setup: false,
                keychain_ca_trust: false,
                ios_simulators: false,
                process_attribution: false,
                power_wake_events: false,
                android_adb: false,
            },
        }
    }

    /// Return the static capability matrix for the current host platform.
    #[must_use]
    pub const fn current() -> Self {
        Self::for_platform(HostPlatform::current())
    }
}

/// Resolve the default per-user Streamglass data directory for the current OS.
///
/// - macOS: `~/Library/Application Support/Streamglass`
/// - Linux: `$XDG_DATA_HOME/streamglass` or `~/.local/share/streamglass`
/// - Windows: `%LOCALAPPDATA%\Streamglass` (falling back to `%USERPROFILE%\AppData\Local\Streamglass`)
#[must_use]
pub fn default_app_data_dir() -> PathBuf {
    let home = non_empty_env_path("HOME");
    let xdg_data_home = non_empty_env_path("XDG_DATA_HOME");
    let local_app_data = non_empty_env_path("LOCALAPPDATA");
    let user_profile = non_empty_env_path("USERPROFILE");
    default_app_data_dir_for(
        HostPlatform::current(),
        home.as_deref(),
        xdg_data_home.as_deref(),
        local_app_data.as_deref(),
        user_profile.as_deref(),
    )
}

/// Resolve the default per-user Streamglass data directory from explicit environment paths.
#[must_use]
pub fn default_app_data_dir_for(
    platform: HostPlatform,
    home: Option<&Path>,
    xdg_data_home: Option<&Path>,
    local_app_data: Option<&Path>,
    user_profile: Option<&Path>,
) -> PathBuf {
    match platform {
        HostPlatform::MacOs => home
            .map(|h| h.join("Library/Application Support/Streamglass"))
            .unwrap_or_else(|| std::env::temp_dir().join("Streamglass")),
        HostPlatform::Windows => {
            if let Some(local) = local_app_data {
                return local.join("Streamglass");
            }
            if let Some(profile) = user_profile {
                return profile.join("AppData").join("Local").join("Streamglass");
            }
            std::env::temp_dir().join("Streamglass")
        }
        HostPlatform::Linux | HostPlatform::Other => {
            if let Some(xdg) = xdg_data_home {
                return xdg.join("streamglass");
            }
            if let Some(h) = home {
                return h.join(".local/share/streamglass");
            }
            std::env::temp_dir().join("streamglass")
        }
    }
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Restrict directory permissions to owner-only (`0o700`) on Unix; no-op on Windows.
pub fn set_private_dir_permissions(dir: &Path) -> Result<(), PlatformError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Open or create a file for reading and writing with owner-only (`0o600`) permissions on Unix.
pub fn open_private_file(path: &Path) -> Result<File, PlatformError> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    Ok(opts.open(path)?)
}
