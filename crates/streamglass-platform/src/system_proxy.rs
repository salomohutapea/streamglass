//! Cross-platform system proxy and root certificate trust backend abstraction.

use std::sync::Arc;

use crate::devices::{
    DeviceActionInput, DeviceService, MonitorStatusResponse, PerformActionResult, QuitPrepareResult,
};
use crate::os::{HostCapabilities, HostPlatform};
use crate::runner::{BoxFuture, PlatformError};

/// Cross-platform backend for managing OS-wide HTTP/HTTPS proxy settings and CA trust.
pub trait SystemProxyBackend: Send + Sync {
    /// Return the host capabilities supported by this backend.
    fn capabilities(&self) -> HostCapabilities;

    /// Query current OS network services and proxy monitor status.
    fn status(&self) -> BoxFuture<'_, Result<MonitorStatusResponse, PlatformError>>;

    /// Enable the OS system proxy pointing at Streamglass.
    fn enable(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>>;

    /// Restore previously saved OS system proxy settings.
    fn disable(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>>;

    /// Install and trust the Streamglass root CA in the OS certificate store.
    fn install_ca(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>>;

    /// Remove the Streamglass root CA from the OS certificate store.
    fn remove_ca(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>>;

    /// Prepare for application shutdown by reverting Streamglass-owned proxy settings.
    fn prepare_quit(&self) -> BoxFuture<'_, Result<QuitPrepareResult, PlatformError>>;

    /// Reconcile active OS proxy settings with the persisted monitor intent.
    fn reconcile(&self, force: bool) -> BoxFuture<'_, Result<(), PlatformError>>;

    /// Propagate a runtime proxy port change to subsequent proxy operations.
    fn set_proxy_port(&self, port: u16);
}

/// macOS [`SystemProxyBackend`] delegating to [`DeviceService`].
#[derive(Debug, Clone)]
pub struct MacOsSystemProxyBackend {
    service: Arc<DeviceService>,
}

impl MacOsSystemProxyBackend {
    /// Wrap an existing [`DeviceService`] instance.
    #[must_use]
    pub fn new(service: Arc<DeviceService>) -> Self {
        Self { service }
    }
}

impl SystemProxyBackend for MacOsSystemProxyBackend {
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities::for_platform(HostPlatform::MacOs)
    }

    fn status(&self) -> BoxFuture<'_, Result<MonitorStatusResponse, PlatformError>> {
        Box::pin(self.service.monitor_status())
    }

    fn enable(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(self.service.perform(DeviceActionInput {
            action: "mac-enable-proxy".to_string(),
            ..Default::default()
        }))
    }

    fn disable(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(self.service.perform(DeviceActionInput {
            action: "mac-restore-proxy".to_string(),
            ..Default::default()
        }))
    }

    fn install_ca(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(self.service.perform(DeviceActionInput {
            action: "mac-trust-ca".to_string(),
            ..Default::default()
        }))
    }

    fn remove_ca(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(async {
            Err(PlatformError::Unsupported(
                "Automatic macOS Keychain CA removal is not supported; remove it in Keychain Access"
                    .to_string(),
            ))
        })
    }

    fn prepare_quit(&self) -> BoxFuture<'_, Result<QuitPrepareResult, PlatformError>> {
        Box::pin(self.service.prepare_quit())
    }

    fn reconcile(&self, force: bool) -> BoxFuture<'_, Result<(), PlatformError>> {
        Box::pin(self.service.reconcile_monitor(force))
    }

    fn set_proxy_port(&self, port: u16) {
        self.service.set_proxy_port(port);
    }
}

/// Fallback [`SystemProxyBackend`] for platforms without OS-level proxy/Keychain automation.
#[derive(Debug, Clone, Copy)]
pub struct UnsupportedSystemProxyBackend {
    platform: HostPlatform,
}

impl UnsupportedSystemProxyBackend {
    /// Construct an unsupported backend reporting errors for `platform`.
    #[must_use]
    pub fn new(platform: HostPlatform) -> Self {
        Self { platform }
    }

    fn unsupported_err<T>(&self) -> Result<T, PlatformError> {
        Err(PlatformError::Unsupported(format!(
            "system proxy operations are not supported on {}",
            self.platform
        )))
    }
}

impl Default for UnsupportedSystemProxyBackend {
    fn default() -> Self {
        Self::new(HostPlatform::current())
    }
}

impl SystemProxyBackend for UnsupportedSystemProxyBackend {
    fn capabilities(&self) -> HostCapabilities {
        HostCapabilities::for_platform(self.platform)
    }

    fn status(&self) -> BoxFuture<'_, Result<MonitorStatusResponse, PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn enable(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn disable(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn install_ca(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn remove_ca(&self) -> BoxFuture<'_, Result<PerformActionResult, PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn prepare_quit(&self) -> BoxFuture<'_, Result<QuitPrepareResult, PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn reconcile(&self, _force: bool) -> BoxFuture<'_, Result<(), PlatformError>> {
        Box::pin(async move { self.unsupported_err() })
    }

    fn set_proxy_port(&self, _port: u16) {}
}

/// Construct the default [`SystemProxyBackend`] for the current host platform.
#[must_use]
pub fn default_system_proxy_backend(service: Arc<DeviceService>) -> Arc<dyn SystemProxyBackend> {
    match HostPlatform::current() {
        HostPlatform::MacOs => Arc::new(MacOsSystemProxyBackend::new(service)),
        other => Arc::new(UnsupportedSystemProxyBackend::new(other)),
    }
}
