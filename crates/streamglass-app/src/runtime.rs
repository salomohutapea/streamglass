//! Unified in-process application runtime managing Tokio background threads,
//! SQLite storage, proxy, management API, MCP server, workspaces, devices, and updater.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Map, Value};
use streamglass_api::{ApiConfig, ApiState};
use streamglass_core::lan_guard;
use streamglass_core::security;
use streamglass_core::storage;
use streamglass_core::{
    AppAttributionResolver, AppAttributionResult, ApplicationInfo as CoreApplicationInfo,
    CaptureRecord, DEFAULT_MANAGEMENT_PORT, DEFAULT_PROXY_PORT,
    DeviceIdentity as CoreDeviceIdentity, EngineState, HttpMessage, WorkspaceSnapshot,
};
use streamglass_mcp::{
    ApprovalBroker, DEFAULT_MCP_PORT, InteractiveApprovalBroker, McpConfig, McpContext, McpServer,
    McpServerOptions, PendingApproval,
};
use streamglass_platform::applications::{
    ApplicationResolver, ApplicationResolverConfig, ClientLookupInput,
};
use streamglass_platform::device_inventory::DefaultMetroProber;
use streamglass_platform::device_setup::DeviceInventory;
use streamglass_platform::devices;
use streamglass_platform::devices::{AdbEnv, DeviceService, DeviceServiceConfig};
use streamglass_platform::instance_lock::InstanceLock;
use streamglass_platform::os;
use streamglass_platform::power::PowerWakeMonitor;
use streamglass_platform::runner::{CommandRunner, PlatformError, TokioCommandRunner};
use streamglass_platform::setup_site;
use streamglass_platform::setup_site::{CertReadFuture, SetupHandler, SetupSite};
use streamglass_platform::updater;
use streamglass_platform::updater::{UpdateChecker, UpdateInfo};
use streamglass_platform::workspaces::{ApplyConfigFn, ReadConfigFn, WorkspaceService};
use streamglass_proxy::{ProxyConfig, ProxyEvent, ProxyRuntime, SharedProxyState};
use streamglass_scripts::ScriptSandbox;
use streamglass_ui::bridge::{
    ApprovalKind as UiApprovalKind, ApprovalRequest as UiApprovalRequest, EngineSnapshot,
    McpStatus, ProductivitySummary, SettingsSnapshot, UiEvent, UiEventSink,
};
use tokio::net::TcpListener;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

const DEVICE_NAME_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const DEVICE_NAME_CACHE_CAP: usize = 512;
const DEVICE_NAME_MAX_ADDRESSES: usize = 128;
const DEVICE_NAME_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// Coalesce rapid engine state pushes during traffic bursts (trailing edge flush).
const STATE_PUSH_COALESCE: Duration = Duration::from_millis(100);
/// Record and SSE updates are collected for this long and sent once per record, so a busy proxy
/// does not push two UI events per request through the channel to the main thread.
const RECORD_PUSH_COALESCE: Duration = Duration::from_millis(33);

/// How often the Mac's LAN addresses are re-read (one system call, no process is started).
const LAN_ADDRESS_POLL: Duration = Duration::from_secs(2);

/// Longest a quit waits for the Mac's and devices' own proxy settings to be restored.
const QUIT_RESTORE_TIMEOUT: Duration = Duration::from_secs(12);

/// Configuration options for starting [`AppRuntime`].
#[derive(Clone)]
pub struct AppRuntimeOptions {
    /// Run without a desktop window, skipping OS UI/update/power hooks when set.
    pub headless: bool,
    /// Override the application data directory.
    pub data_dir: Option<PathBuf>,
    /// Override the HTTP/HTTPS proxy listen port (`0` for ephemeral).
    pub proxy_port: Option<u16>,
    /// Override the loopback management API listen port (`0` for ephemeral).
    pub api_port: Option<u16>,
    /// Override the MCP server listen port (`0` for ephemeral).
    pub mcp_port: Option<u16>,
    /// Enable the MCP server on startup and persist the setting to `mcp.json`.
    pub enable_mcp: bool,
    /// Acquire the single-instance lock file in `data_dir`.
    pub acquire_instance_lock: bool,
    /// Disable automatic update checks.
    pub disable_update_check: bool,
    /// Disable the macOS IOKit wake-from-sleep monitor.
    pub disable_power_monitor: bool,
    /// Optional custom command runner (used by tests to mock OS tools).
    pub command_runner: Option<Arc<dyn CommandRunner>>,
}

impl Default for AppRuntimeOptions {
    fn default() -> Self {
        Self {
            headless: false,
            data_dir: None,
            proxy_port: None,
            api_port: None,
            mcp_port: None,
            enable_mcp: false,
            acquire_instance_lock: true,
            disable_update_check: false,
            disable_power_monitor: false,
            command_runner: None,
        }
    }
}

impl std::fmt::Debug for AppRuntimeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppRuntimeOptions")
            .field("headless", &self.headless)
            .field("data_dir", &self.data_dir)
            .field("proxy_port", &self.proxy_port)
            .field("api_port", &self.api_port)
            .field("mcp_port", &self.mcp_port)
            .field("enable_mcp", &self.enable_mcp)
            .field("acquire_instance_lock", &self.acquire_instance_lock)
            .field("disable_update_check", &self.disable_update_check)
            .field("disable_power_monitor", &self.disable_power_monitor)
            .finish()
    }
}

/// Guard keeping the desktop OS termination signal listener active until dropped.
#[must_use = "dropping the guard cancels the desktop OS shutdown signal listener"]
pub struct DesktopSignalGuard {
    cancel: CancellationToken,
}

impl Drop for DesktopSignalGuard {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct RuntimeHolder {
    rt: Mutex<Option<tokio::runtime::Runtime>>,
}

impl Drop for RuntimeHolder {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.lock().take() {
            // Never drop a Tokio runtime inside another Tokio worker context.
            if tokio::runtime::Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                drop(rt);
            }
        }
    }
}

fn block_on_send<F: Future + Send>(handle: &tokio::runtime::Handle, fut: F) -> F::Output
where
    F::Output: Send,
{
    if let Ok(curr) = tokio::runtime::Handle::try_current() {
        if curr.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return tokio::task::block_in_place(|| handle.block_on(fut));
        }
        return std::thread::scope(|scope| match scope.spawn(|| handle.block_on(fut)).join() {
            Ok(out) => out,
            Err(payload) => std::panic::resume_unwind(payload),
        });
    }
    handle.block_on(fut)
}

struct PlatformAttributionAdapter {
    resolver: Arc<ApplicationResolver>,
    handle: tokio::runtime::Handle,
}

impl AppAttributionResolver for PlatformAttributionAdapter {
    fn can_attribute_client(&self, client_host: &str) -> bool {
        self.resolver.is_local_host(client_host)
    }

    fn resolve_client(
        &self,
        client_host: &str,
        client_port: u16,
        proxy_port: u16,
    ) -> Option<AppAttributionResult> {
        let is_local = self.resolver.is_local_host(client_host);
        let ident = block_on_send(
            &self.handle,
            self.resolver.resolve_client(ClientLookupInput {
                client_host: client_host.to_string(),
                client_port,
                proxy_port: Some(proxy_port),
            }),
        );
        let application = ident.application.map(|app| CoreApplicationInfo {
            id: Some(app.id),
            name: Some(app.name),
            kind: Some(app.kind),
            pid: Some(app.pid),
            bundle_id: app.bundle_id,
            platform: app.platform,
            icon: app.icon,
            extra: Map::new(),
        });
        let device = if is_local {
            match ident.device {
                Some(d) => CoreDeviceIdentity {
                    device_id: Some(d.id),
                    device_name: Some(d.name),
                    device_kind: Some(d.kind),
                },
                None => CoreDeviceIdentity::default(),
            }
        } else {
            CoreDeviceIdentity::default()
        };
        Some(AppAttributionResult {
            client_is_local: Some(is_local),
            application,
            device,
        })
    }

    fn resolve_icon(&self, app_id: &str) -> Option<String> {
        block_on_send(&self.handle, self.resolver.resolve_icon(app_id)).and_then(|res| res.icon)
    }
}

struct CachedDeviceName {
    name: Option<String>,
    cached_at: Instant,
}

#[derive(Default)]
struct UiSinks {
    sinks: Mutex<Vec<UiEventSink>>,
    has_any: AtomicBool,
}

impl UiSinks {
    fn is_empty(&self) -> bool {
        !self.has_any.load(Ordering::Acquire)
    }

    fn push(&self, sink: UiEventSink) {
        let mut guard = self.sinks.lock();
        guard.push(sink);
        self.has_any.store(true, Ordering::Release);
    }

    fn broadcast(&self, event: UiEvent) {
        if self.is_empty() {
            return;
        }
        let mut guard = self.sinks.lock();
        if guard.is_empty() {
            self.has_any.store(false, Ordering::Release);
            return;
        }
        if guard.len() == 1 {
            if !guard[0].send(event) {
                guard.clear();
                self.has_any.store(false, Ordering::Release);
            }
            return;
        }
        guard.retain(|sink| sink.send(event.clone()));
        if guard.is_empty() {
            self.has_any.store(false, Ordering::Release);
        }
    }
}

struct RuntimeInner {
    data_dir: PathBuf,
    instance_lock: Mutex<Option<InstanceLock>>,
    state: SharedProxyState,
    proxy: ProxyRuntime,
    api_addr: SocketAddr,
    api_token: String,
    api_shutdown: CancellationToken,
    api_task: Mutex<Option<JoinHandle<()>>>,
    workspaces: Arc<WorkspaceService>,
    device_service: DeviceService,
    setup_site: SetupSite,
    updater: UpdateChecker,
    update_check_enabled: bool,
    approval_broker: Arc<InteractiveApprovalBroker>,
    mcp_config_path: PathBuf,
    mcp_requested_port: u16,
    mcp_config_lock: tokio::sync::Mutex<()>,
    mcp_server: tokio::sync::Mutex<Option<McpServer>>,
    mcp_config: Mutex<McpConfig>,
    mcp_warning: Mutex<Option<String>>,
    runner: Arc<dyn CommandRunner>,
    lan_addresses: Arc<Mutex<Vec<String>>>,
    device_names_cache: Mutex<HashMap<String, CachedDeviceName>>,
    ui_sinks: Arc<UiSinks>,
    bg_shutdown: CancellationToken,
    bg_tasks: Mutex<Vec<JoinHandle<()>>>,
    power_monitor: Mutex<Option<PowerWakeMonitor>>,
    wake_in_flight: Arc<AtomicBool>,
    keep_captures: bool,
    shutting_down: AtomicBool,
    shutdown_done_tx: tokio::sync::watch::Sender<bool>,
    handle: tokio::runtime::Handle,
    // Keep last so tasks, listeners, services, and locks drop before the Tokio runtime exits.
    _rt_holder: RuntimeHolder,
}

impl RuntimeInner {
    async fn shutdown_async_components(&self) {
        self.bg_shutdown.cancel();

        // 1. Reject in-flight interactive approvals, then stop the MCP server, the management API
        // and the setup page together. macOS gives a quitting app limited time, and the Mac's own
        // proxy settings still have to be restored, so none of them may take long.
        self.approval_broker.set_shutting_down(true);
        self.api_shutdown.cancel();
        let mcp_srv = self.mcp_server.lock().await.take();
        let api_handle = self.api_task.lock().take();
        let close_mcp = async {
            if let Some(srv) = mcp_srv {
                srv.close().await;
            }
        };
        let close_api = async {
            if let Some(handle) = api_handle {
                let _ = handle.await;
            }
        };
        let _ = tokio::join!(
            tokio::time::timeout(Duration::from_secs(2), close_mcp),
            tokio::time::timeout(Duration::from_secs(2), close_api),
            tokio::time::timeout(Duration::from_secs(3), self.setup_site.close()),
        );

        // 2. Restore proxies while the listener is still available to clients.
        let restore = async {
            match self.device_service.prepare_quit().await {
                Ok(result)
                    if !result.errors.is_empty() || !result.remaining_proxy_targets.is_empty() =>
                {
                    tracing::warn!(errors = ?result.errors, remaining = ?result.remaining_proxy_targets,
                        "proxy restoration was incomplete during shutdown");
                }
                Err(err) => {
                    tracing::warn!(%err, "DeviceService::prepare_quit failed during shutdown");
                }
                _ => {}
            }
            self.device_service.dispose().await;
        };
        if tokio::time::timeout(QUIT_RESTORE_TIMEOUT, restore)
            .await
            .is_err()
        {
            tracing::warn!("proxy restoration timed out during shutdown; it is retried at launch");
        }

        // Stop the listener after restoration and flush pending capture writes.
        self.proxy.stop(Some("Streamglass shutting down")).await;

        // 6. Stop background event forwarders.
        let tasks: Vec<JoinHandle<()>> = self.bg_tasks.lock().drain(..).collect();
        for task in tasks {
            let _ = tokio::time::timeout(Duration::from_millis(500), task).await;
        }
    }

    fn cleanup_storage_and_lock(&self) {
        // 7. SQLite shutdown cleanup. Pinned and saved captures survive, as they do at startup.
        {
            let mut guard = self.state.lock();
            if !self.keep_captures
                && let Err(err) = guard.clear_unpinned_captures()
            {
                tracing::warn!(%err, "clearing captures failed during shutdown");
            }
            if let Err(err) = guard.storage.shutdown_cleanup(true) {
                tracing::warn!(%err, "Storage::shutdown_cleanup failed during shutdown");
            }
        }

        // 8. Release instance lock.
        let _ = self.instance_lock.lock().take();
    }
}

impl Drop for RuntimeInner {
    fn drop(&mut self) {
        if let Some(mut monitor) = self.power_monitor.lock().take() {
            monitor.stop();
        }
        if self
            .shutting_down
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.handle.block_on(self.shutdown_async_components());
        } else {
            self.bg_shutdown.cancel();
            self.approval_broker.set_shutting_down(true);
            self.api_shutdown.cancel();
        }
        self.cleanup_storage_and_lock();
        let _ = self.shutdown_done_tx.send(true);
    }
}

struct StartupResources {
    proxy: ProxyRuntime,
    api_shutdown: CancellationToken,
    api_task: Option<JoinHandle<()>>,
    setup_site: Option<SetupSite>,
    device_service: Option<DeviceService>,
}

impl StartupResources {
    async fn stop_all(mut self) {
        self.api_shutdown.cancel();
        if let Some(task) = self.api_task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        if let Some(setup_site) = self.setup_site.take() {
            setup_site.close().await;
        }
        self.proxy.stop(Some("Streamglass startup aborted")).await;
        if let Some(device_service) = self.device_service.take() {
            if let Err(err) = device_service.prepare_quit().await {
                tracing::warn!(%err, "DeviceService::prepare_quit failed during startup rollback");
            }
            device_service.dispose().await;
        }
    }
}

struct PostProxyInit {
    workspaces: Arc<WorkspaceService>,
    setup_site: SetupSite,
    device_service: DeviceService,
    updater: UpdateChecker,
    update_check_enabled: bool,
    approval_broker: Arc<InteractiveApprovalBroker>,
    mcp_config_path: PathBuf,
    mcp_server: Option<McpServer>,
    mcp_config: McpConfig,
    mcp_warning: Option<String>,
}

/// Unified in-process application runtime shared by desktop UI, `--headless`, and E2E tests.
#[derive(Clone)]
pub struct AppRuntime {
    inner: Arc<RuntimeInner>,
}

impl std::fmt::Debug for AppRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppRuntime")
            .field("data_dir", &self.inner.data_dir)
            .field("api_addr", &self.inner.api_addr)
            .field("proxy_addr", &self.proxy_addr())
            .finish()
    }
}

impl AppRuntime {
    /// Start the full Streamglass runtime on a dedicated multi-threaded Tokio runtime.
    pub fn start(opts: AppRuntimeOptions) -> anyhow::Result<Self> {
        use anyhow::Context as _;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("streamglass-rt")
            .build()
            .context("failed to build Tokio runtime")?;
        let handle = rt.handle().clone();

        let data_dir = resolve_data_dir(opts.data_dir.clone())?;
        let no_lock_env = std::env::var("STREAMGLASS_NO_INSTANCE_LOCK")
            .ok()
            .as_deref()
            == Some("1");
        let instance_lock = if opts.acquire_instance_lock && !no_lock_env {
            let lock_path = data_dir.join("streamglass.lock");
            let guard = InstanceLock::try_acquire(&lock_path)
                .with_context(|| format!("failed to open instance lock {}", lock_path.display()))?;
            match guard {
                Some(lock) => Some(lock),
                None => {
                    return Err(anyhow::anyhow!(
                        "Another Streamglass instance is already running"
                    ));
                }
            }
        } else {
            None
        };

        let keep_captures = std::env::var("STREAMGLASS_KEEP_CAPTURES").ok().as_deref() == Some("1");
        let runner: Arc<dyn CommandRunner> = opts
            .command_runner
            .clone()
            .unwrap_or_else(|| Arc::new(TokioCommandRunner));

        let requested_api_port = opts
            .api_port
            .or_else(|| env_u16("STREAMGLASS_API_PORT"))
            .unwrap_or(DEFAULT_MANAGEMENT_PORT);
        let requested_proxy_port = opts
            .proxy_port
            .or_else(|| env_u16("STREAMGLASS_PROXY_PORT"));
        let requested_mcp_port = opts
            .mcp_port
            .or_else(|| env_u16("STREAMGLASS_MCP_PORT"))
            .unwrap_or(DEFAULT_MCP_PORT);

        let api_token = generate_random_hex_token();
        let mcp_approval_key = security::mcp_approval_key_from_env()
            .unwrap_or_else(InteractiveApprovalBroker::generate_approval_key);

        let api_listener = handle
            .block_on(TcpListener::bind(("127.0.0.1", requested_api_port)))
            .with_context(|| {
                format!("failed to bind management API on 127.0.0.1:{requested_api_port}")
            })?;
        let api_addr = api_listener
            .local_addr()
            .context("failed to read management API local address")?;
        let api_port = api_addr.port();

        let open_default_proxy_port = match requested_proxy_port {
            Some(0) | None => None,
            Some(p) => Some(p),
        };
        let mut engine = EngineState::open(&data_dir, api_port, open_default_proxy_port)
            .context("failed to open EngineState")?;

        if !keep_captures {
            engine
                .clear_unpinned_captures()
                .context("startup capture cleanup failed")?;
        }

        if let Some(p) = requested_proxy_port {
            if p != 0 && p < 1024 {
                return Err(anyhow::anyhow!(
                    "Proxy port must be 1024..65535 (or 0 for ephemeral), got {p}"
                ));
            }
            if p == api_port {
                return Err(anyhow::anyhow!(
                    "Proxy port {p} must differ from management port {api_port}"
                ));
            }
            engine.settings.proxy_port = p;
        }
        let initial_proxy_port = engine.settings.proxy_port;
        let state: SharedProxyState = Arc::new(Mutex::new(engine));

        let lan_addresses: Arc<Mutex<Vec<String>>> =
            Arc::new(Mutex::new(streamglass_platform::lan_addresses::list()));
        let sandbox = Arc::new(ScriptSandbox::new());
        let mut resolver_cfg = ApplicationResolverConfig::with_defaults(
            effective_proxy_port(initial_proxy_port),
            Arc::clone(&runner),
        );
        let lan_for_resolver = Arc::clone(&lan_addresses);
        resolver_cfg.get_interface_addresses = Arc::new(move || lan_for_resolver.lock().clone());
        resolver_cfg.socket_source = streamglass_platform::socket_owners::default_socket_source();
        let app_resolver = Arc::new(ApplicationResolver::new(resolver_cfg));
        let attribution_adapter: Arc<dyn AppAttributionResolver> =
            Arc::new(PlatformAttributionAdapter {
                resolver: app_resolver,
                handle: handle.clone(),
            });

        let mut proxy_cfg = ProxyConfig::new(data_dir.join("mitmproxy"));
        proxy_cfg.script_sandbox = Some(sandbox);
        proxy_cfg.app_resolver = Some(attribution_adapter);
        proxy_cfg.mcp_approval_key = Some(mcp_approval_key.clone());

        let proxy = {
            let _rt_guard = handle.enter();
            ProxyRuntime::with_config(Arc::clone(&state), proxy_cfg)
                .context("ProxyRuntime init failed")?
        };

        let proxy_should_start = state.lock().settings.proxy_enabled;
        if proxy_should_start {
            match handle.block_on(proxy.start()) {
                Ok(bound_addr) => {
                    if requested_proxy_port == Some(0) {
                        state.lock().settings.proxy_port = bound_addr.port();
                    }
                }
                Err(err) => {
                    if opts.headless || requested_proxy_port == Some(0) {
                        return Err(anyhow::anyhow!("failed to start proxy: {err}"));
                    }
                    tracing::warn!(
                        %err,
                        "Proxy listener failed to start on launch; UI will display status"
                    );
                }
            }
        }

        let initial_effective_proxy_port = effective_proxy_port(state.lock().settings.proxy_port);

        let mut api_cfg = ApiConfig::with_env(api_port, api_token.clone());
        api_cfg.mcp_approval_key = Some(mcp_approval_key.clone());
        let api_state = ApiState::new(proxy.clone(), api_cfg);
        let api_router = streamglass_api::build_router(api_state);
        let api_shutdown = CancellationToken::new();
        let api_shutdown_srv = api_shutdown.clone();
        let api_task = handle.spawn(async move {
            let srv = axum::serve(api_listener, api_router).with_graceful_shutdown(async move {
                api_shutdown_srv.cancelled().await;
            });
            if let Err(err) = srv.await {
                tracing::error!(%err, "management API server exited with error");
            }
        });

        let ui_sinks = Arc::new(UiSinks::default());
        let mut resources = StartupResources {
            proxy: proxy.clone(),
            api_shutdown: api_shutdown.clone(),
            api_task: Some(api_task),
            setup_site: None,
            device_service: None,
        };

        let init = match init_after_proxy(
            &opts,
            &handle,
            &data_dir,
            &state,
            &runner,
            &lan_addresses,
            &ui_sinks,
            initial_effective_proxy_port,
            &api_token,
            mcp_approval_key,
            requested_mcp_port,
            &mut resources,
        ) {
            Ok(init) => init,
            Err(err) => {
                handle.block_on(resources.stop_all());
                if let Err(cleanup_err) = state.lock().storage.shutdown_cleanup(true) {
                    tracing::warn!(
                        %cleanup_err,
                        "Storage::shutdown_cleanup failed during startup rollback"
                    );
                }
                drop(rt);
                return Err(err);
            }
        };

        let api_task = Mutex::new(resources.api_task.take());
        let bg_shutdown = CancellationToken::new();
        let mut bg_tasks = spawn_event_forwarders(
            &handle,
            &proxy,
            &state,
            &init.approval_broker,
            &lan_addresses,
            &ui_sinks,
            &bg_shutdown,
        );
        bg_tasks.push(spawn_lan_address_watcher(
            &handle,
            &proxy,
            &state,
            &lan_addresses,
            &ui_sinks,
            &bg_shutdown,
        ));
        bg_tasks.push(spawn_system_proxy_follower(
            &handle,
            &proxy,
            &state,
            &init.device_service,
            &bg_shutdown,
        ));
        bg_tasks.push(spawn_setup_site_lan_follower(
            &handle,
            &proxy,
            &state,
            &init.setup_site,
            &bg_shutdown,
        ));
        bg_tasks.push(spawn_launch_monitor_restore(
            &handle,
            &init.device_service,
            &bg_shutdown,
        ));
        let (shutdown_done_tx, _) = tokio::sync::watch::channel(false);

        let inner = Arc::new(RuntimeInner {
            data_dir,
            instance_lock: Mutex::new(instance_lock),
            state,
            proxy,
            api_addr,
            api_token,
            api_shutdown,
            api_task,
            workspaces: init.workspaces,
            device_service: init.device_service,
            setup_site: init.setup_site,
            updater: init.updater,
            update_check_enabled: init.update_check_enabled,
            approval_broker: init.approval_broker,
            mcp_config_path: init.mcp_config_path,
            mcp_requested_port: requested_mcp_port,
            mcp_config_lock: tokio::sync::Mutex::new(()),
            mcp_server: tokio::sync::Mutex::new(init.mcp_server),
            mcp_config: Mutex::new(init.mcp_config),
            mcp_warning: Mutex::new(init.mcp_warning),
            runner,
            lan_addresses,
            device_names_cache: Mutex::new(HashMap::new()),
            ui_sinks,
            bg_shutdown,
            bg_tasks: Mutex::new(bg_tasks),
            power_monitor: Mutex::new(None),
            wake_in_flight: Arc::new(AtomicBool::new(false)),
            keep_captures,
            shutting_down: AtomicBool::new(false),
            shutdown_done_tx,
            handle,
            _rt_holder: RuntimeHolder {
                rt: Mutex::new(Some(rt)),
            },
        });

        if !opts.headless && !opts.disable_power_monitor {
            let weak = Arc::downgrade(&inner);
            match PowerWakeMonitor::start(Arc::new(move || recover_after_wake(&weak))) {
                Ok(monitor) => {
                    *inner.power_monitor.lock() = Some(monitor);
                }
                Err(err) => {
                    tracing::warn!(
                        %err,
                        "PowerWakeMonitor failed to start; automatic wake recovery disabled"
                    );
                }
            }
        }

        Ok(Self { inner })
    }

    /// Run a future to completion on the runtime's Tokio executor.
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        self.inner.handle.block_on(fut)
    }

    /// Enter the runtime's Tokio context on the current thread.
    #[must_use]
    pub fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
        self.inner.handle.enter()
    }

    /// Borrow the underlying Tokio runtime handle.
    #[must_use]
    pub fn handle(&self) -> &tokio::runtime::Handle {
        &self.inner.handle
    }

    /// Return the resolved Streamglass data directory path.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    /// Borrow the shared in-memory and SQLite-backed proxy state.
    #[must_use]
    pub fn state(&self) -> &SharedProxyState {
        &self.inner.state
    }

    /// Borrow the embedded HTTP/HTTPS proxy runtime.
    #[must_use]
    pub fn proxy(&self) -> &ProxyRuntime {
        &self.inner.proxy
    }

    /// Return the bound proxy listener address if currently running.
    #[must_use]
    pub fn proxy_addr(&self) -> Option<SocketAddr> {
        self.inner.proxy.listen_addr()
    }

    /// Return the bound loopback management API socket address.
    #[must_use]
    pub fn api_addr(&self) -> SocketAddr {
        self.inner.api_addr
    }

    /// Return the bearer token required for management API requests.
    #[must_use]
    pub fn api_token(&self) -> &str {
        &self.inner.api_token
    }

    /// Return the bound loopback MCP server address if currently running.
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    #[must_use]
    pub fn mcp_addr(&self) -> Option<SocketAddr> {
        let port = self.block_on(async {
            self.inner
                .mcp_server
                .lock()
                .await
                .as_ref()
                .map(McpServer::port)
        })?;
        Some(SocketAddr::from(([127, 0, 0, 1], port)))
    }

    /// Borrow the saved configuration workspace service.
    #[must_use]
    pub fn workspaces(&self) -> &WorkspaceService {
        &self.inner.workspaces
    }

    /// Borrow the platform device and macOS system proxy service.
    #[must_use]
    pub fn device_service(&self) -> &DeviceService {
        &self.inner.device_service
    }

    /// Borrow the phone certificate/PAC setup HTTP server.
    #[must_use]
    pub fn setup_site(&self) -> &SetupSite {
        &self.inner.setup_site
    }

    /// Synchronize the phone setup HTTP server with current LAN and proxy-port settings.
    pub async fn sync_setup_site(&self) {
        sync_setup_site_from_state(&self.inner.state, &self.inner.setup_site).await;
    }

    /// Borrow the interactive MCP approval broker.
    #[must_use]
    pub fn approval_broker(&self) -> &InteractiveApprovalBroker {
        &self.inner.approval_broker
    }

    /// Return whether automatic update checks are enabled for this session.
    #[must_use]
    pub fn update_check_enabled(&self) -> bool {
        self.inner.update_check_enabled
    }

    /// Update the active proxy port used by device/Mac proxy helpers.
    pub fn set_proxy_port(&self, port: u16) {
        self.inner
            .device_service
            .set_proxy_port(effective_proxy_port(port));
    }

    /// Resolve reverse-DNS or local display names for up to 128 client IP addresses.
    pub fn resolve_device_names(
        &self,
        addresses: &[String],
    ) -> Result<BTreeMap<String, String>, String> {
        if addresses.len() > DEVICE_NAME_MAX_ADDRESSES {
            return Err("Invalid addresses".to_string());
        }
        let mut parsed_items: Vec<(String, IpAddr)> = Vec::with_capacity(addresses.len());
        for raw in addresses {
            let Some(ip) = lan_guard::parse_address(raw) else {
                return Err("Invalid addresses".to_string());
            };
            parsed_items.push((raw.clone(), ip));
        }
        if parsed_items.is_empty() {
            return Ok(BTreeMap::new());
        }

        let now = Instant::now();
        let mut resolved_map = BTreeMap::new();
        let mut pending: Vec<(String, IpAddr)> = Vec::new();
        {
            let cache = self.inner.device_names_cache.lock();
            for (raw, ip) in parsed_items {
                if let Some(entry) = cache.get(&raw)
                    && now.saturating_duration_since(entry.cached_at) < DEVICE_NAME_CACHE_TTL
                {
                    if let Some(name) = &entry.name {
                        resolved_map.insert(raw, name.clone());
                    }
                    continue;
                }
                if !pending.iter().any(|(existing, _)| existing == &raw) {
                    pending.push((raw, ip));
                }
            }
        }

        if pending.is_empty() {
            return Ok(resolved_map);
        }

        let runner = Arc::clone(&self.inner.runner);
        let looked_up = block_on_send(&self.inner.handle, async move {
            let mut join_set = JoinSet::new();
            for (raw, ip) in pending {
                let runner_ref = Arc::clone(&runner);
                join_set.spawn(async move {
                    let name = lookup_device_name(runner_ref.as_ref(), ip).await;
                    (raw, name)
                });
            }
            let mut results = Vec::new();
            while let Some(res) = join_set.join_next().await {
                if let Ok(pair) = res {
                    results.push(pair);
                }
            }
            results
        });

        let mut cache = self.inner.device_names_cache.lock();
        if cache.len() > DEVICE_NAME_CACHE_CAP {
            cache.clear();
        }
        let cached_at = Instant::now();
        for (raw, name) in looked_up {
            cache.insert(
                raw.clone(),
                CachedDeviceName {
                    name: name.clone(),
                    cached_at,
                },
            );
            if let Some(resolved) = name {
                resolved_map.insert(raw, resolved);
            }
        }
        Ok(resolved_map)
    }

    /// Check GitHub releases for an available Streamglass update.
    pub async fn check_updates(&self, force: bool) -> Option<UpdateInfo> {
        if !self.inner.update_check_enabled {
            return None;
        }
        let info = self.inner.updater.check(force).await;
        if info.is_some() {
            broadcast_ui_event(&self.inner.ui_sinks, UiEvent::UpdateAvailable(info.clone()));
        }
        info
    }

    /// Register a UI event sink to receive pushed state and record updates.
    pub fn subscribe_ui(&self, sink: UiEventSink) {
        self.inner.ui_sinks.push(sink);
    }

    /// Push a fresh [`EngineSnapshot`] to all subscribed UI sinks.
    pub fn emit_state_updated(&self) {
        if self.inner.ui_sinks.is_empty() {
            return;
        }
        let snapshot = self.snapshot();
        broadcast_ui_event(
            &self.inner.ui_sinks,
            UiEvent::StateUpdated(Box::new(snapshot)),
        );
    }

    /// Build a full [`EngineSnapshot`] directly from the current engine state.
    #[must_use]
    pub fn snapshot(&self) -> EngineSnapshot {
        let lan_addrs = self.inner.lan_addresses.lock().clone();
        snapshot_closing_expired(&self.inner.state, &self.inner.proxy, &lan_addrs)
    }

    /// Return the current settings and proxy listener status snapshot.
    #[must_use]
    pub fn settings_snapshot(&self) -> SettingsSnapshot {
        let guard = self.inner.state.lock();
        SettingsSnapshot {
            settings: guard.settings.clone(),
            proxy_running: guard.proxy_running,
            proxy_error: guard.proxy_error.clone(),
        }
    }

    /// List all pending interactive MCP approval requests.
    #[must_use]
    pub fn pending_approvals(&self) -> Vec<UiApprovalRequest> {
        self.inner
            .approval_broker
            .list_pending()
            .into_iter()
            .map(convert_pending_approval)
            .collect()
    }

    /// Return the current MCP server status synchronously.
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    #[must_use]
    pub fn mcp_status(&self) -> McpStatus {
        self.block_on(self.mcp_status_async())
    }

    async fn mcp_status_async(&self) -> McpStatus {
        let (running, url) = {
            let guard = self.inner.mcp_server.lock().await;
            match guard.as_ref() {
                Some(srv) => (true, srv.url()),
                None => {
                    let port = if self.inner.mcp_requested_port == 0 {
                        DEFAULT_MCP_PORT
                    } else {
                        self.inner.mcp_requested_port
                    };
                    (false, format!("http://127.0.0.1:{port}/mcp"))
                }
            }
        };
        let cfg = self.inner.mcp_config.lock().clone();
        let warning = self.inner.mcp_warning.lock().clone();
        McpStatus {
            enabled: cfg.enabled,
            running,
            url,
            token_masked: streamglass_mcp::mask_token(&cfg.token),
            warning,
            redirect_approvals: cfg.approved_redirects,
        }
    }

    /// Persist `enabled` to `mcp.json`, start/stop the MCP listener, and notify UI subscribers.
    pub async fn set_mcp_enabled(&self, enabled: bool) -> anyhow::Result<McpStatus> {
        let _cfg_guard = self.inner.mcp_config_lock.lock().await;
        let mut cfg = streamglass_mcp::load_mcp_config(&self.inner.mcp_config_path).await?;
        cfg.enabled = enabled;
        streamglass_mcp::save_mcp_config(&self.inner.mcp_config_path, &cfg).await?;
        *self.inner.mcp_config.lock() = cfg.clone();

        self.sync_mcp_listener(&cfg).await?;
        let status = self.mcp_status_async().await;
        broadcast_ui_event(
            &self.inner.ui_sinks,
            UiEvent::McpStatusChanged(status.clone()),
        );
        Ok(status)
    }

    /// Rotate the persisted MCP bearer token, restart the MCP listener if active, and notify UI.
    pub async fn rotate_mcp_token(&self) -> anyhow::Result<McpStatus> {
        let _cfg_guard = self.inner.mcp_config_lock.lock().await;
        let cfg = streamglass_mcp::rotate_mcp_token(&self.inner.mcp_config_path).await?;
        *self.inner.mcp_config.lock() = cfg.clone();

        self.sync_mcp_listener(&cfg).await?;
        let status = self.mcp_status_async().await;
        broadcast_ui_event(
            &self.inner.ui_sinks,
            UiEvent::McpStatusChanged(status.clone()),
        );
        Ok(status)
    }

    /// Remove a previously approved MCP redirect target from `mcp.json` and notify UI.
    pub async fn forget_mcp_redirect(&self, target: &str) -> anyhow::Result<McpStatus> {
        let _cfg_guard = self.inner.mcp_config_lock.lock().await;
        let cfg =
            streamglass_mcp::forget_approved_redirect(&self.inner.mcp_config_path, target).await?;
        *self.inner.mcp_config.lock() = cfg;
        let status = self.mcp_status_async().await;
        broadcast_ui_event(
            &self.inner.ui_sinks,
            UiEvent::McpStatusChanged(status.clone()),
        );
        Ok(status)
    }

    /// Format the client MCP configuration snippet containing the live URL and bearer token.
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    #[must_use]
    pub fn mcp_copy_config(&self) -> String {
        let status = self.mcp_status();
        let token = self.inner.mcp_config.lock().token.clone();
        streamglass_mcp::client_config_snippet(&status.url, &token)
    }

    async fn sync_mcp_listener(&self, cfg: &McpConfig) -> anyhow::Result<()> {
        let mut server_slot = self.inner.mcp_server.lock().await;
        if let Some(prev) = server_slot.take() {
            prev.close().await;
        }
        let approval_gen = self.inner.approval_broker.bump_generation();
        if cfg.enabled {
            let bound_broker: Arc<dyn ApprovalBroker> =
                self.inner.approval_broker.bind_generation(approval_gen);
            let ctx = McpContext::new(
                Arc::clone(&self.inner.state),
                Some(self.inner.proxy.clone()),
                Some(Arc::clone(&self.inner.workspaces)),
                bound_broker,
            )
            .with_redactions(vec![self.inner.api_token.clone()]);
            let opts =
                McpServerOptions::new(&cfg.token, ctx).with_port(self.inner.mcp_requested_port);
            match McpServer::start(opts).await {
                Ok(srv) => {
                    *self.inner.mcp_warning.lock() = None;
                    *server_slot = Some(srv);
                }
                Err(err) => {
                    *self.inner.mcp_warning.lock() = Some(err.to_string());
                    return Err(err.into());
                }
            }
        } else {
            *self.inner.mcp_warning.lock() = None;
        }
        Ok(())
    }

    /// Build the single-line JSON readiness payload for `--headless`.
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    #[must_use]
    pub fn readiness_json(&self) -> String {
        let proxy_addr = self.proxy_addr().map(|a| a.to_string());
        let mcp_addr = self.mcp_addr().map(|a| a.to_string());
        serde_json::json!({
            "status": "ready",
            "proxyAddr": proxy_addr,
            "apiAddr": self.inner.api_addr.to_string(),
            "apiToken": self.inner.api_token,
            "mcpAddr": mcp_addr,
            "dataDir": self.inner.data_dir.to_string_lossy(),
        })
        .to_string()
    }

    /// Block waiting for `SIGINT` or `SIGTERM` (used by `--headless`).
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    pub fn wait_for_shutdown_signal(&self) {
        if let Err(err) = self.block_on(wait_for_os_shutdown_signal()) {
            tracing::warn!(%err, "failed to register OS shutdown signal handler");
        }
    }

    /// Register a background OS termination signal listener (`SIGTERM`/`SIGINT` on Unix,
    /// `ctrl_c` elsewhere) for desktop mode so system proxies are reverted before exit.
    pub fn install_desktop_shutdown_signal(&self) -> DesktopSignalGuard {
        let cancel = CancellationToken::new();
        let cancel_task = cancel.clone();
        let runtime = self.clone();
        self.inner.handle.spawn(async move {
            tokio::select! {
                _ = cancel_task.cancelled() => {}
                sig_res = wait_for_os_shutdown_signal() => {
                    match sig_res {
                        Ok(()) => {
                            runtime.shutdown_async().await;
                            std::process::exit(0);
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "failed to register desktop OS shutdown signal handler"
                            );
                        }
                    }
                }
            }
        });
        DesktopSignalGuard { cancel }
    }

    /// Gracefully and idempotently stop MCP, API, SetupSite, ProxyRuntime, revert Streamglass-owned
    /// device settings, run SQLite shutdown cleanup, and release the single-instance lock.
    ///
    /// # Panics
    ///
    /// Panics if invoked from inside a Tokio runtime thread.
    pub fn shutdown(&self) {
        if self
            .inner
            .shutting_down
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let mut rx = self.inner.shutdown_done_tx.subscribe();
            if !*rx.borrow() {
                let _ = self.block_on(async move {
                    while !*rx.borrow_and_update() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                });
            }
            return;
        }

        let power_monitor = self.inner.power_monitor.lock().take();
        if let Some(mut monitor) = power_monitor {
            monitor.stop();
        }

        self.block_on(self.inner.shutdown_async_components());
        self.inner.cleanup_storage_and_lock();
        let _ = self.inner.shutdown_done_tx.send(true);
    }

    /// Async counterpart to [`AppRuntime::shutdown`] for use inside Tokio tasks.
    pub async fn shutdown_async(&self) {
        if self
            .inner
            .shutting_down
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            let mut rx = self.inner.shutdown_done_tx.subscribe();
            while !*rx.borrow_and_update() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
            return;
        }

        let monitor = self.inner.power_monitor.lock().take();
        if let Some(mut monitor) = monitor {
            let _ = tokio::task::spawn_blocking(move || monitor.stop()).await;
        }

        self.inner.shutdown_async_components().await;
        self.inner.cleanup_storage_and_lock();
        let _ = self.inner.shutdown_done_tx.send(true);
    }
}

#[allow(clippy::too_many_arguments)]
fn init_after_proxy(
    opts: &AppRuntimeOptions,
    handle: &tokio::runtime::Handle,
    data_dir: &Path,
    state: &SharedProxyState,
    runner: &Arc<dyn CommandRunner>,
    lan_addresses: &Arc<Mutex<Vec<String>>>,
    ui_sinks: &Arc<UiSinks>,
    initial_effective_proxy_port: u16,
    api_token: &str,
    mcp_approval_key: Vec<u8>,
    requested_mcp_port: u16,
    resources: &mut StartupResources,
) -> anyhow::Result<PostProxyInit> {
    use anyhow::Context as _;

    let proxy = resources.proxy.clone();
    let workspaces = {
        let st_read = Arc::clone(state);
        let read_fn: ReadConfigFn = Arc::new(move || {
            let st = Arc::clone(&st_read);
            Box::pin(async move {
                let snap = st.lock().workspace_snapshot();
                serde_json::to_value(snap).map_err(|e| PlatformError::InvalidInput(e.to_string()))
            })
        });

        let st_apply = Arc::clone(state);
        let proxy_apply = proxy.clone();
        let sinks_apply = Arc::clone(ui_sinks);
        let lan_apply = Arc::clone(lan_addresses);
        let apply_fn: ApplyConfigFn = Arc::new(move |map| {
            let st = Arc::clone(&st_apply);
            let px = proxy_apply.clone();
            let sinks = Arc::clone(&sinks_apply);
            let lan = Arc::clone(&lan_apply);
            Box::pin(async move {
                let snap: WorkspaceSnapshot = serde_json::from_value(Value::Object(map))
                    .map_err(|e| PlatformError::InvalidInput(e.to_string()))?;
                let prev_tls = {
                    let mut guard = st.lock();
                    let prev = guard.settings.tls_domains.clone();
                    guard
                        .apply_workspace(snap)
                        .map_err(|e| PlatformError::InvalidInput(e.to_string()))?;
                    prev
                };
                px.interrupt_newly_inspected_tunnels(&prev_tls);
                let addrs = lan.lock().clone();
                let snapshot = snapshot_closing_expired(&st, &px, &addrs);
                broadcast_ui_event(&sinks, UiEvent::StateUpdated(Box::new(snapshot)));
                Ok(())
            })
        });

        let ws = handle
            .block_on(WorkspaceService::open(
                data_dir.join("workspaces.json"),
                read_fn,
                apply_fn,
            ))
            .context("failed to initialize WorkspaceService")?;
        Arc::new(ws)
    };

    let setup_site = {
        let proxy_cert = proxy.clone();
        let read_cert = Arc::new(move || {
            let pem = proxy_cert.public_ca_pem().to_string();
            Box::pin(async move { Ok(pem) }) as CertReadFuture
        });
        let lan_addrs = Arc::clone(lan_addresses);
        let get_addrs = Arc::new(move || lan_addrs.lock().clone());
        let st_port = Arc::clone(state);
        let get_proxy_port = Arc::new(move || st_port.lock().settings.proxy_port);
        let st_setup_port = Arc::clone(state);
        let get_setup_port = Arc::new(move || {
            setup_site::default_setup_port(effective_proxy_port(
                st_setup_port.lock().settings.proxy_port,
            ))
        });
        let handler = Arc::new(SetupHandler::new(
            read_cert,
            get_addrs,
            get_proxy_port,
            get_setup_port,
        ));
        SetupSite::new(handler, "0.0.0.0")
    };
    resources.setup_site = Some(setup_site.clone());
    let setup_for_proxy = setup_site.clone();
    proxy.set_setup_port_provider(Arc::new(move || setup_for_proxy.status().port));
    handle.block_on(sync_setup_site_from_state(state, &setup_site));

    let device_service = {
        let mut dev_cfg = DeviceServiceConfig::with_defaults(
            data_dir.to_path_buf(),
            proxy.ca_cert_path().to_path_buf(),
            initial_effective_proxy_port,
            Arc::clone(runner),
        );
        dev_cfg.adb_env = AdbEnv::from_process();
        dev_cfg.metro_prober = Arc::new(DefaultMetroProber);
        let proxy_listen = proxy.clone();
        let st_listen = Arc::clone(state);
        dev_cfg.ensure_proxy_listening = Arc::new(move || {
            let px = proxy_listen.clone();
            let st = Arc::clone(&st_listen);
            Box::pin(async move {
                if !px.is_running() {
                    {
                        let mut guard = st.lock();
                        guard.settings.proxy_enabled = true;
                        guard.publish_proxy_enabled();
                    }
                    px.start()
                        .await
                        .map(|_| ())
                        .map_err(|e| PlatformError::Command(e.to_string()))?;
                }
                Ok(())
            })
        });
        let proxy_status = proxy.clone();
        dev_cfg.proxy_listening = Arc::new(move || proxy_status.is_running());
        let st_lan = Arc::clone(state);
        let lan_for_dev = Arc::clone(lan_addresses);
        let setup_for_dev = setup_site.clone();
        dev_cfg.get_lan_info = Arc::new(move || {
            let st = Arc::clone(&st_lan);
            let addrs = lan_for_dev.lock().clone();
            let setup = setup_for_dev.clone();
            Box::pin(async move {
                let (enabled, proxy_port) = {
                    let guard = st.lock();
                    (
                        guard.settings.listen_host == "0.0.0.0",
                        guard.settings.proxy_port,
                    )
                };
                let setup_port = setup.status().port.unwrap_or_else(|| {
                    setup_site::default_setup_port(effective_proxy_port(proxy_port))
                });
                Ok(devices::get_lan_info(&addrs, enabled, setup_port))
            })
        });
        let sinks_dev = Arc::clone(ui_sinks);
        dev_cfg.emit_inventory = Arc::new(move |inv: DeviceInventory| {
            broadcast_ui_event(&sinks_dev, UiEvent::DeviceStatusChanged(Box::new(inv)));
        });
        let _rt_guard = handle.enter();
        DeviceService::try_new(dev_cfg).context("failed to initialize DeviceService")?
    };
    resources.device_service = Some(device_service.clone());
    handle
        .block_on(device_service.setup.start())
        .context("failed to start DeviceSetupService")?;

    let is_packaged = !cfg!(debug_assertions)
        || std::env::var("STREAMGLASS_PACKAGED").ok().as_deref() == Some("1");
    let update_check_enabled =
        !opts.disable_update_check && updater::is_update_check_enabled(is_packaged);
    let updater = UpdateChecker::with_defaults(env!("CARGO_PKG_VERSION"));

    let approval_broker = InteractiveApprovalBroker::new(Some(mcp_approval_key));
    let mcp_config_path = data_dir.join("mcp.json");
    let mut mcp_cfg = handle
        .block_on(streamglass_mcp::load_mcp_config(&mcp_config_path))
        .context("failed to load mcp.json")?;
    if opts.enable_mcp && !mcp_cfg.enabled {
        mcp_cfg.enabled = true;
        handle
            .block_on(streamglass_mcp::save_mcp_config(&mcp_config_path, &mcp_cfg))
            .context("failed to save mcp.json")?;
    }

    let (mcp_server, mcp_warning) = if mcp_cfg.enabled {
        let approval_gen = approval_broker.generation();
        let bound_broker: Arc<dyn ApprovalBroker> = approval_broker.bind_generation(approval_gen);
        let ctx = McpContext::new(
            Arc::clone(state),
            Some(proxy),
            Some(Arc::clone(&workspaces)),
            bound_broker,
        )
        .with_redactions(vec![api_token.to_string()]);
        let server_opts = McpServerOptions::new(&mcp_cfg.token, ctx).with_port(requested_mcp_port);
        match handle.block_on(McpServer::start(server_opts)) {
            Ok(srv) => (Some(srv), None),
            Err(err) => {
                if opts.headless || opts.enable_mcp {
                    return Err(anyhow::anyhow!("failed to start MCP server: {err}"));
                }
                tracing::warn!(%err, "MCP server failed to start; continuing disabled");
                (None, Some(err.to_string()))
            }
        }
    } else {
        (None, None)
    };

    Ok(PostProxyInit {
        workspaces,
        setup_site,
        device_service,
        updater,
        update_check_enabled,
        approval_broker,
        mcp_config_path,
        mcp_server,
        mcp_config: mcp_cfg,
        mcp_warning,
    })
}

/// Normalize an unconfigured or privileged proxy port (`< 1024`) to [`DEFAULT_PROXY_PORT`].
#[must_use]
pub(crate) fn effective_proxy_port(port: u16) -> u16 {
    if port < 1024 {
        DEFAULT_PROXY_PORT
    } else {
        port
    }
}

pub(crate) fn tidy_host_name(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('.');
    let lower = trimmed.to_ascii_lowercase();
    let suffixes = [".local", ".lan", ".home", ".localdomain"];
    let stripped = suffixes
        .iter()
        .find_map(|suffix| {
            lower
                .ends_with(suffix)
                .then(|| &trimmed[..trimmed.len() - suffix.len()])
        })
        .unwrap_or(trimmed);
    stripped.chars().take(80).collect()
}

fn validate_and_tidy_hostname(raw: &str, ip_str: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed == ip_str || lan_guard::parse_address(trimmed).is_some() {
        return None;
    }
    let tidy = tidy_host_name(trimmed);
    (!tidy.is_empty()).then_some(tidy)
}

async fn run_timed_command(
    runner: &dyn CommandRunner,
    program: &str,
    args: &[&str],
) -> Option<String> {
    let out = tokio::time::timeout(DEVICE_NAME_LOOKUP_TIMEOUT, runner.run(program, args))
        .await
        .ok()?
        .ok()?;
    out.is_success().then_some(out.stdout)
}

async fn lookup_device_name(runner: &dyn CommandRunner, ip: IpAddr) -> Option<String> {
    if ip.is_loopback() {
        let stdout = run_timed_command(runner, "hostname", &[]).await?;
        let line = stdout.lines().next()?.trim();
        let tidy = tidy_host_name(line);
        return (!tidy.is_empty()).then_some(tidy);
    }

    let ip_str = ip.to_string();
    #[cfg(target_os = "macos")]
    {
        if let Some(stdout) = run_timed_command(
            runner,
            "dscacheutil",
            &["-q", "host", "-a", "ip_address", &ip_str],
        )
        .await
        {
            for line in stdout.lines() {
                if let Some(rest) = line.strip_prefix("name:")
                    && let Some(name) = validate_and_tidy_hostname(rest, &ip_str)
                {
                    return Some(name);
                }
            }
        }
        if let Some(stdout) = run_timed_command(runner, "host", &[&ip_str]).await {
            for line in stdout.lines() {
                if let Some((_, host_part)) = line.split_once(" domain name pointer ")
                    && let Some(name) = validate_and_tidy_hostname(host_part, &ip_str)
                {
                    return Some(name);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(stdout) = run_timed_command(runner, "getent", &["hosts", &ip_str]).await {
            for line in stdout.lines() {
                if let Some(host_part) = line.split_whitespace().nth(1)
                    && let Some(name) = validate_and_tidy_hostname(host_part, &ip_str)
                {
                    return Some(name);
                }
            }
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (runner, ip_str);
    }

    None
}

struct WakeInFlightGuard(Arc<AtomicBool>);

impl Drop for WakeInFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn recover_after_wake(weak: &Weak<RuntimeInner>) {
    let Some(inner) = weak.upgrade() else {
        return;
    };
    if inner.shutting_down.load(Ordering::Acquire) {
        return;
    }
    if inner
        .wake_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let guard = WakeInFlightGuard(Arc::clone(&inner.wake_in_flight));
    let handle = inner.handle.clone();
    let weak_inner = Arc::downgrade(&inner);
    drop(inner);
    handle.spawn(async move {
        let _guard = guard;
        let Some(inner) = weak_inner.upgrade() else {
            return;
        };
        if inner.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Err(err) = inner.proxy.wake().await {
            tracing::warn!(%err, "ProxyRuntime::wake failed after system wake");
        }
        if inner.shutting_down.load(Ordering::Acquire) {
            return;
        }
        if let Err(err) = inner.device_service.reconcile_monitor(true).await {
            tracing::warn!(%err, "DeviceService::reconcile_monitor failed after system wake");
        }
    });
}

async fn wait_for_os_shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix;
        let mut sigterm = unix::signal(unix::SignalKind::terminate())?;
        let mut sigint = unix::signal(unix::SignalKind::interrupt())?;
        tokio::select! {
            _ = sigterm.recv() => {},
            _ = sigint.recv() => {},
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

fn push_snapshot_to_sinks(
    st_proxy: &SharedProxyState,
    proxy: &ProxyRuntime,
    lan_proxy: &Mutex<Vec<String>>,
    sinks_proxy: &UiSinks,
) {
    let addrs = lan_proxy.lock().clone();
    let snap = snapshot_closing_expired(st_proxy, proxy, &addrs);
    broadcast_ui_event(sinks_proxy, UiEvent::StateUpdated(Box::new(snap)));
}

/// Keep the Mac's LAN addresses current while the app runs. Joining another network, connecting a
/// VPN or waking up elsewhere changes them; everything that shows or checks the address (toolbar,
/// Settings, setup QR code and page, app attribution) reads the shared list updated here.
fn spawn_lan_address_watcher(
    handle: &tokio::runtime::Handle,
    proxy: &ProxyRuntime,
    state: &SharedProxyState,
    lan_addresses: &Arc<Mutex<Vec<String>>>,
    ui_sinks: &Arc<UiSinks>,
    shutdown: &CancellationToken,
) -> JoinHandle<()> {
    let proxy = proxy.clone();
    let state = Arc::clone(state);
    let lan_addresses = Arc::clone(lan_addresses);
    let ui_sinks = Arc::clone(ui_sinks);
    let cancel = shutdown.clone();
    handle.spawn(async move {
        let mut ticker = tokio::time::interval(LAN_ADDRESS_POLL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {}
            }
            let current = streamglass_platform::lan_addresses::list();
            if !replace_if_changed(&lan_addresses, current) {
                continue;
            }
            tracing::info!("LAN addresses changed");
            proxy.network_changed();
            if !ui_sinks.is_empty() {
                push_snapshot_to_sinks(&state, &proxy, &lan_addresses, &ui_sinks);
            }
        }
    })
}

/// Store `next` and report whether it differs from the previous list.
fn replace_if_changed(shared: &Mutex<Vec<String>>, next: Vec<String>) -> bool {
    let mut guard = shared.lock();
    if *guard == next {
        return false;
    }
    *guard = next;
    true
}

/// Resume Mac capture at launch, as the Electron app did (`restoreMonitor()` after the device
/// service starts). Quitting restores the network's own proxy settings, so without this the
/// Mac sends no traffic through Streamglass until capture is toggled. Does nothing unless Mac
/// monitoring was enabled. Runs in the background so `networksetup` calls do not delay the
/// window, and is cancelled by shutdown before quit-time restoration runs.
fn spawn_launch_monitor_restore(
    handle: &tokio::runtime::Handle,
    device_service: &DeviceService,
    shutdown: &CancellationToken,
) -> JoinHandle<()> {
    let devices = device_service.clone();
    let cancel = shutdown.clone();
    handle.spawn(async move {
        tokio::select! {
            _ = cancel.cancelled() => {}
            res = devices.restore_monitor(true) => {
                if let Err(err) = res {
                    tracing::warn!(%err, "Mac proxy monitoring did not resume at launch");
                }
            }
        }
    })
}

/// Return the new `proxy_enabled` value when it differs from the last one seen. The first
/// observation only records the startup value.
fn proxy_enabled_transition(last: &mut Option<bool>, now: bool) -> Option<bool> {
    let previous = last.replace(now);
    previous.filter(|was| *was != now).map(|_| now)
}

/// Hand the Mac's network back when the user stops the proxy, and resume Mac monitoring when
/// it starts again. Follows the `proxy_enabled` setting, not listener status, so port
/// conflicts and wake restarts do not release anything. Quit restoration is handled by
/// `shutdown_async_components`, which cancels this task first.
/// True when the LAN-facing phone setup page may keep listening: only while LAN access is on.
pub(crate) fn setup_site_allowed(settings: &streamglass_core::Settings) -> bool {
    settings.lan_access_enabled()
}

fn desired_setup_site_target(state: &SharedProxyState) -> (bool, u16) {
    let guard = state.lock();
    (
        setup_site_allowed(&guard.settings),
        setup_site::default_setup_port(effective_proxy_port(guard.settings.proxy_port)),
    )
}

async fn sync_setup_site_from_state(state: &SharedProxyState, setup_site: &SetupSite) {
    let (enabled, port) = desired_setup_site_target(state);
    setup_site.sync(enabled, port).await;
}

/// Keep the LAN-facing phone setup page in sync with LAN access and proxy-port settings,
/// whichever path (desktop, API, MCP, workspace load) changed them. Every settings change
/// publishes a proxy state event, so turning LAN access off stops the page immediately and
/// turning it on (or changing `proxyPort`) binds the matching setup port.
fn spawn_setup_site_lan_follower(
    handle: &tokio::runtime::Handle,
    proxy: &ProxyRuntime,
    state: &SharedProxyState,
    setup_site: &SetupSite,
    shutdown: &CancellationToken,
) -> JoinHandle<()> {
    let mut rx = proxy.subscribe();
    let st = Arc::clone(state);
    let site = setup_site.clone();
    let cancel = shutdown.clone();
    handle.spawn(async move {
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                res = rx.recv() => match res {
                    Ok(ProxyEvent::StateChanged { .. } | ProxyEvent::ProxyStatusChanged { .. })
                    | Err(RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(RecvError::Closed) => break,
                },
            }
            sync_setup_site_from_state(&st, &site).await;
        }
    })
}

/// Track whether a port conflict blocks the listener; true once when it starts after one.
fn port_recovered(blocked: &mut bool, running: bool, has_error: bool) -> bool {
    std::mem::replace(blocked, has_error) && running && !has_error
}

fn spawn_system_proxy_follower(
    handle: &tokio::runtime::Handle,
    proxy: &ProxyRuntime,
    state: &SharedProxyState,
    device_service: &DeviceService,
    shutdown: &CancellationToken,
) -> JoinHandle<()> {
    let published = state.lock().published();
    let mut rx = published.subscribe_proxy_enabled();
    let initial = *rx.borrow_and_update();
    let mut status = proxy.subscribe();
    let mut port_blocked = !state.lock().proxy_error.is_empty();
    let state = Arc::clone(state);
    let devices = device_service.clone();
    let cancel = shutdown.clone();
    handle.spawn(async move {
        let mut last = Some(initial);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                res = rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                }
                res = status.recv() => {
                    match res {
                        Ok(ProxyEvent::ProxyStatusChanged { .. }) | Err(RecvError::Lagged(_)) => {}
                        Ok(_) => continue,
                        Err(RecvError::Closed) => break,
                    }
                    let (running, has_error) = {
                        let guard = state.lock();
                        (guard.proxy_running, !guard.proxy_error.is_empty())
                    };
                    // Mac monitoring gives up while the port is taken, so resume it here.
                    if port_recovered(&mut port_blocked, running, has_error)
                        && !cancel.is_cancelled()
                        && let Err(err) = devices.restore_monitor(false).await
                    {
                        tracing::warn!(%err, "Mac proxy monitoring did not resume once the port was free");
                    }
                    continue;
                }
            }
            let enabled = *rx.borrow_and_update();
            let Some(enabled) = proxy_enabled_transition(&mut last, enabled) else {
                continue;
            };
            if cancel.is_cancelled() {
                break;
            }
            if enabled {
                if let Err(err) = devices.restore_monitor(false).await {
                    tracing::warn!(%err, "Mac proxy monitoring did not resume after proxy start");
                }
            } else {
                match devices.release_system_proxy().await {
                    Ok(result)
                        if !result.errors.is_empty()
                            || !result.remaining_proxy_targets.is_empty() =>
                    {
                        tracing::warn!(errors = ?result.errors,
                            remaining = ?result.remaining_proxy_targets,
                            "system proxy restoration was incomplete after proxy stop");
                    }
                    Err(err) => {
                        tracing::warn!(%err, "system proxy was not restored after proxy stop");
                    }
                    _ => {}
                }
            }
        }
    })
}

fn spawn_event_forwarders(
    handle: &tokio::runtime::Handle,
    proxy: &ProxyRuntime,
    state: &SharedProxyState,
    broker: &Arc<InteractiveApprovalBroker>,
    lan_addresses: &Arc<Mutex<Vec<String>>>,
    ui_sinks: &Arc<UiSinks>,
    shutdown: &CancellationToken,
) -> Vec<JoinHandle<()>> {
    let mut rx_proxy = proxy.subscribe();
    let proxy_conns = proxy.clone();
    let st_proxy = Arc::clone(state);
    let published_proxy = state.lock().published();
    let lan_proxy = Arc::clone(lan_addresses);
    let sinks_proxy = Arc::clone(ui_sinks);
    let cancel_proxy = shutdown.clone();
    let proxy_task = handle.spawn(async move {
        let mut last_state_push: Option<tokio::time::Instant> = None;
        let mut state_dirty = false;
        let flush_sleep = tokio::time::sleep(Duration::from_secs(3600));
        tokio::pin!(flush_sleep);
        let mut dirty_records = RecordUiBatch::default();
        let record_sleep = tokio::time::sleep(Duration::from_secs(3600));
        tokio::pin!(record_sleep);

        loop {
            let mut flush_now = false;
            let mut schedule_state = false;

            tokio::select! {
                _ = cancel_proxy.cancelled() => break,
                _ = &mut flush_sleep, if state_dirty => {
                    flush_now = true;
                }
                _ = &mut record_sleep, if !dirty_records.is_empty() => {
                    if !sinks_proxy.is_empty() {
                        for event in dirty_records.take(published_proxy.revision()) {
                            broadcast_ui_event(&sinks_proxy, event);
                        }
                    } else {
                        dirty_records.take(0);
                    }
                }
                res = rx_proxy.recv() => match res {
                    Ok(
                        ProxyEvent::StateChanged { .. }
                        | ProxyEvent::ProxyStatusChanged { .. }
                        | ProxyEvent::ReplayJobUpdated { .. },
                    )
                    | Err(RecvError::Lagged(_)) => {
                        schedule_state = true;
                    }
                    Ok(ProxyEvent::RecordUpdated { id, .. }) => {
                        if !sinks_proxy.is_empty() {
                            if dirty_records.is_empty() {
                                record_sleep
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + RECORD_PUSH_COALESCE);
                            }
                            dirty_records.record(id);
                        }
                    }
                    Ok(ProxyEvent::SseEvent {
                        record_id,
                        sequence,
                    }) => {
                        if !sinks_proxy.is_empty() {
                            if dirty_records.is_empty() {
                                record_sleep
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + RECORD_PUSH_COALESCE);
                            }
                            dirty_records.sse(record_id, sequence);
                        }
                    }
                    Ok(ProxyEvent::GateOpened { .. } | ProxyEvent::GateResolved { .. }) => {
                        if !sinks_proxy.is_empty() {
                            let pending = st_proxy.lock().pending_summary();
                            broadcast_ui_event(&sinks_proxy, UiEvent::PendingGatesChanged(pending));
                        }
                    }
                    Err(RecvError::Closed) => break,
                },
            }

            if schedule_state {
                if sinks_proxy.is_empty() {
                    state_dirty = false;
                } else {
                    let now = tokio::time::Instant::now();
                    match last_state_push {
                        Some(prev) if now.duration_since(prev) < STATE_PUSH_COALESCE => {
                            if !state_dirty {
                                state_dirty = true;
                                flush_sleep.as_mut().reset(prev + STATE_PUSH_COALESCE);
                            }
                        }
                        _ => flush_now = true,
                    }
                }
            }

            if flush_now {
                if !sinks_proxy.is_empty() {
                    push_snapshot_to_sinks(&st_proxy, &proxy_conns, &lan_proxy, &sinks_proxy);
                    last_state_push = Some(tokio::time::Instant::now());
                }
                state_dirty = false;
            }
        }
    });

    let mut rx_approvals = broker.subscribe();
    let sinks_approvals = Arc::clone(ui_sinks);
    let cancel_approvals = shutdown.clone();
    let approval_task = handle.spawn(async move {
        loop {
            let items = tokio::select! {
                _ = cancel_approvals.cancelled() => break,
                res = rx_approvals.recv() => match res {
                    Ok(list) => list,
                    Err(RecvError::Lagged(_)) => continue,
                    Err(RecvError::Closed) => break,
                },
            };
            let converted: Vec<UiApprovalRequest> =
                items.into_iter().map(convert_pending_approval).collect();
            broadcast_ui_event(&sinks_approvals, UiEvent::ApprovalRequested(converted));
        }
    });

    vec![proxy_task, approval_task]
}

/// Record and SSE updates waiting for the next coalesced push. Ids keep first-seen order so the
/// UI sees the same relative order it would have seen event by event.
#[derive(Default)]
struct RecordUiBatch {
    records: Vec<String>,
    record_set: HashSet<String>,
    sse: Vec<(String, u64)>,
    sse_index: HashMap<String, usize>,
}

impl RecordUiBatch {
    fn is_empty(&self) -> bool {
        self.records.is_empty() && self.sse.is_empty()
    }

    fn record(&mut self, id: String) {
        if self.record_set.insert(id.clone()) {
            self.records.push(id);
        }
    }

    fn sse(&mut self, id: String, sequence: u64) {
        match self.sse_index.get(&id) {
            Some(&ix) => self.sse[ix].1 = sequence,
            None => {
                self.sse_index.insert(id.clone(), self.sse.len());
                self.sse.push((id, sequence));
            }
        }
    }

    /// Everything collected so far as UI events (one per record, newest values), emptying it.
    fn take(&mut self, revision: u64) -> Vec<UiEvent> {
        self.record_set.clear();
        self.sse_index.clear();
        let mut out = Vec::with_capacity(self.records.len() + self.sse.len());
        out.extend(
            self.records
                .drain(..)
                .map(|record_id| UiEvent::RecordUpdated {
                    record_id,
                    revision,
                }),
        );
        out.extend(
            self.sse
                .drain(..)
                .map(|(record_id, event_count)| UiEvent::SseEventsAppended {
                    record_id,
                    event_count,
                }),
        );
        out
    }
}

fn broadcast_ui_event(sinks: &UiSinks, event: UiEvent) {
    sinks.broadcast(event);
}

pub(crate) fn convert_pending_approval(item: PendingApproval) -> UiApprovalRequest {
    let kind = match item.kind {
        streamglass_mcp::ApprovalKind::Send => UiApprovalKind::Send,
        streamglass_mcp::ApprovalKind::Redirect => UiApprovalKind::Redirect,
        streamglass_mcp::ApprovalKind::Response => UiApprovalKind::Response,
        streamglass_mcp::ApprovalKind::Unlock => UiApprovalKind::Unlock,
        streamglass_mcp::ApprovalKind::Script => UiApprovalKind::Script,
        streamglass_mcp::ApprovalKind::Workspace => UiApprovalKind::Workspace,
        streamglass_mcp::ApprovalKind::Other(_) => UiApprovalKind::Other,
    };
    let details = item
        .detail
        .into_iter()
        .map(|line| match line.split_once(": ") {
            Some((k, v)) => (k.to_string(), v.to_string()),
            None => (String::new(), line),
        })
        .collect();
    UiApprovalRequest {
        id: item.id,
        kind,
        title: item.title,
        details,
        source: item.source,
        expires_at_ms: item.expires_at_ms,
    }
}

/// Build a snapshot, then close the connections of any LAN device whose 24h approval expired
/// while building it, exactly as manual removal does.
fn snapshot_closing_expired(
    state: &SharedProxyState,
    proxy: &ProxyRuntime,
    lan_addresses: &[String],
) -> EngineSnapshot {
    let (snapshot, closed) = {
        let mut guard = state.lock();
        let snapshot = build_engine_snapshot(&mut guard, lan_addresses);
        (snapshot, guard.take_closed_lan_connections())
    };
    if !closed.is_empty() {
        proxy.close_connection_ids(&closed);
    }
    snapshot
}

/// Build an [`EngineSnapshot`] directly in memory without JSON serialization round-trips.
/// Expired LAN devices are pruned through [`EngineState::prune_lan_devices`], which queues their
/// connections for closing; use [`snapshot_closing_expired`] so the queue is drained.
pub(crate) fn build_engine_snapshot(
    engine: &mut EngineState,
    lan_addresses: &[String],
) -> EngineSnapshot {
    let now = storage::now_epoch_secs();
    let (lan_requests, prune, persisted) = engine.prune_lan_devices(now);
    if !prune.expired_ips.is_empty() {
        engine.mark_settings_changed();
        if let Err(err) = persisted {
            tracing::warn!(%err, "failed to persist expired LAN device approvals");
        }
    } else if prune.changed {
        engine.mark_settings_changed();
    }

    let (rows, app_icons) = engine.snapshot_rows_and_icons();
    let config = engine.snapshot_config();

    EngineSnapshot {
        revision: engine.revision,
        instance: engine.instance.clone(),
        settings: config.settings,
        records: rows,
        app_icons,
        lan_requests,
        lan_device_ttl_seconds: streamglass_core::DEVICE_TTL_SECONDS as u64,
        lan_addresses: lan_addresses.to_vec(),
        rules: config.rules,
        rules_revision: engine.rules_revision,
        folders: config.folders,
        traffic_tools: config.traffic_tools,
        traffic_tools_revision: engine.traffic_tools_revision,
        pending: engine.pending_summary(),
        productivity: ProductivitySummary {
            revision: engine.productivity_revision,
            fields: engine.productivity.fields.len(),
            assertions: engine
                .productivity
                .assertions
                .iter()
                .filter(|a| a.enabled)
                .count(),
            replay_running: engine.replay_running,
        },
        scenarios: config.scenarios,
        saved_filters: config.saved_filters,
    }
}

fn redact_secrets(text: &mut String, secrets: &[&str]) -> bool {
    let mut changed = false;
    for secret in secrets {
        if !secret.is_empty() && text.contains(secret) {
            *text = text.replace(secret, "[redacted]");
            changed = true;
        }
    }
    changed
}

fn redact_http_message(msg: &mut HttpMessage, secrets: &[&str]) {
    use base64::Engine as _;

    for (key, value) in &mut msg.headers {
        let lower = key.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization" | "proxy-authorization" | "cookie" | "set-cookie" | "x-api-key"
        ) {
            *value = "[redacted]".to_string();
        } else {
            redact_secrets(value, secrets);
        }
    }
    if let Some(ref mut url) = msg.url {
        redact_secrets(url, secrets);
    }
    if redact_secrets(&mut msg.body, secrets) && !msg.body_base64.is_empty() {
        msg.body_base64 = base64::engine::general_purpose::STANDARD.encode(msg.body.as_bytes());
    }
    if let Some(ref mut preview) = msg.body_preview {
        redact_secrets(preview, secrets);
    }
}

pub(crate) fn sanitize_record_export(rec: &CaptureRecord, secrets: &[&str]) -> CaptureRecord {
    use base64::Engine as _;

    let mut out = rec.exported();
    redact_secrets(&mut out.url, secrets);
    if let Some(ref mut req) = out.request {
        redact_http_message(req, secrets);
    }
    if let Some(ref mut resp) = out.response {
        redact_http_message(resp, secrets);
    }
    for event in &mut out.events {
        if let Some(ref mut data) = event.data {
            redact_secrets(data, secrets);
        }
        if let Some(ref mut raw) = event.raw
            && redact_secrets(raw, secrets)
            && event.raw_base64.is_some()
        {
            event.raw_base64 =
                Some(base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()));
        }
    }
    out
}

/// Resolve the Streamglass data directory (`explicit` -> `STREAMGLASS_DATA_DIR` -> OS default)
/// and ensure it exists as an absolute path with `0o700` permissions on Unix.
pub fn resolve_data_dir(explicit: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;

    let chosen = explicit
        .or_else(|| {
            std::env::var_os("STREAMGLASS_DATA_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(os::default_app_data_dir);

    std::fs::create_dir_all(&chosen)
        .with_context(|| format!("failed to create data directory {}", chosen.display()))?;
    if let Err(err) = os::set_private_dir_permissions(&chosen) {
        tracing::warn!(
            %err,
            path = %chosen.display(),
            "failed to apply private directory permissions"
        );
    }
    let abs = std::fs::canonicalize(&chosen).unwrap_or_else(|_| {
        if chosen.is_absolute() {
            chosen
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(&chosen))
                .unwrap_or(chosen)
        }
    });
    Ok(abs)
}

fn env_u16(key: &str) -> Option<u16> {
    std::env::var(key).ok().and_then(|v| v.trim().parse().ok())
}

fn generate_random_hex_token() -> String {
    use std::fmt::Write as _;

    use rand::Rng as _;

    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Helper for `WorkspaceService` filenames.
pub(crate) fn sanitize_export_stem(raw: &str, fallback: &str) -> String {
    let clean: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = clean.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lan_addresses_report_a_change_only_when_the_list_differs() {
        let shared = parking_lot::Mutex::new(vec!["192.168.1.20".to_string()]);
        assert!(!super::replace_if_changed(
            &shared,
            vec!["192.168.1.20".into()]
        ));
        assert!(super::replace_if_changed(&shared, vec!["10.0.0.5".into()]));
        assert_eq!(*shared.lock(), ["10.0.0.5"]);
        assert!(super::replace_if_changed(&shared, Vec::new()));
        assert!(shared.lock().is_empty());
    }

    #[test]
    fn record_ui_batch_sends_one_event_per_record_with_latest_values() {
        let mut batch = super::RecordUiBatch::default();
        assert!(batch.is_empty());
        batch.record("a".into());
        batch.record("b".into());
        batch.record("a".into());
        batch.sse("a".into(), 1);
        batch.sse("c".into(), 7);
        batch.sse("a".into(), 4);
        assert!(!batch.is_empty());
        let events = batch.take(9);
        assert_eq!(
            events,
            vec![
                UiEvent::RecordUpdated {
                    record_id: "a".into(),
                    revision: 9
                },
                UiEvent::RecordUpdated {
                    record_id: "b".into(),
                    revision: 9
                },
                UiEvent::SseEventsAppended {
                    record_id: "a".into(),
                    event_count: 4
                },
                UiEvent::SseEventsAppended {
                    record_id: "c".into(),
                    event_count: 7
                },
            ]
        );
        assert!(batch.is_empty());
        // Reusable after a flush.
        batch.record("a".into());
        assert_eq!(batch.take(10).len(), 1);
    }

    #[test]
    fn proxy_enabled_transition_reports_only_changes_after_startup() {
        let mut last = None;
        assert_eq!(super::proxy_enabled_transition(&mut last, true), None);
        assert_eq!(super::proxy_enabled_transition(&mut last, true), None);
        assert_eq!(
            super::proxy_enabled_transition(&mut last, false),
            Some(false)
        );
        assert_eq!(super::proxy_enabled_transition(&mut last, false), None);
        assert_eq!(super::proxy_enabled_transition(&mut last, true), Some(true));
    }

    use streamglass_core::SseEvent;

    use super::*;

    #[test]
    fn setup_site_runs_only_with_lan_access_on() {
        let mut settings = streamglass_core::Settings::default();
        assert!(
            !setup_site_allowed(&settings),
            "LAN access is off by default"
        );
        settings.listen_host = "0.0.0.0".into();
        assert!(setup_site_allowed(&settings));
        settings.listen_host = "127.0.0.1".into();
        assert!(!setup_site_allowed(&settings));
    }

    #[test]
    fn effective_proxy_port_uses_default_below_1024() {
        assert_eq!(effective_proxy_port(0), DEFAULT_PROXY_PORT);
        assert_eq!(effective_proxy_port(80), DEFAULT_PROXY_PORT);
        assert_eq!(effective_proxy_port(1023), DEFAULT_PROXY_PORT);
        assert_eq!(effective_proxy_port(1024), 1024);
        assert_eq!(effective_proxy_port(9090), 9090);
    }

    #[test]
    fn tidy_host_name_strips_local_suffixes_and_truncates() {
        assert_eq!(tidy_host_name("My-Mac.local."), "My-Mac");
        assert_eq!(tidy_host_name("phone.LAN"), "phone");
        assert_eq!(tidy_host_name("host.home."), "host");
        assert_eq!(tidy_host_name("dev.localdomain"), "dev");
        assert_eq!(tidy_host_name("api.example.com."), "api.example.com");
        assert_eq!(tidy_host_name(&"a".repeat(100)).len(), 80);
    }

    #[test]
    fn sanitize_record_export_redacts_secrets_in_url_headers_body_and_events() {
        use base64::Engine as _;

        let secret = "secret-api-token-xyz";
        let rec = CaptureRecord {
            id: "rec-1".into(),
            kind: "request".into(),
            url: format!("https://example.test/api?token={secret}"),
            method: "POST".into(),
            state: "complete".into(),
            request: Some(HttpMessage {
                url: Some(format!("https://example.test/api?token={secret}")),
                headers: vec![
                    ("Authorization".into(), "Bearer super-secret".into()),
                    ("X-Custom".into(), format!("val={secret}")),
                ],
                body: format!(r#"{{"token":"{secret}"}}"#),
                body_base64: base64::engine::general_purpose::STANDARD
                    .encode(format!(r#"{{"token":"{secret}"}}"#)),
                body_preview: Some(format!("preview:{secret}")),
                ..Default::default()
            }),
            response: Some(HttpMessage {
                headers: vec![("Set-Cookie".into(), "sid=abc".into())],
                body: format!("resp:{secret}"),
                body_preview: Some(format!("resp-prev:{secret}")),
                ..Default::default()
            }),
            events: vec![SseEvent {
                sequence: 1,
                data: Some(format!(r#"{{"tok":"{secret}"}}"#)),
                raw: Some(format!("data: {{\"tok\":\"{secret}\"}}\n\n")),
                ..Default::default()
            }],
            ..Default::default()
        };

        let sanitized = sanitize_record_export(&rec, &[secret]);
        assert!(!sanitized.url.contains(secret));
        assert!(sanitized.url.contains("[redacted]"));

        let req = sanitized.request.as_ref().expect("sanitized request");
        assert!(!req.url.as_deref().unwrap_or("").contains(secret));
        assert_eq!(req.headers[0].1, "[redacted]");
        assert_eq!(req.headers[1].1, "val=[redacted]");
        assert!(!req.body.contains(secret));
        let decoded_req_b64 = base64::engine::general_purpose::STANDARD
            .decode(&req.body_base64)
            .expect("decode sanitized body_base64");
        assert!(!String::from_utf8_lossy(&decoded_req_b64).contains(secret));
        assert!(!req.body_preview.as_deref().unwrap_or("").contains(secret));

        let resp = sanitized.response.as_ref().expect("sanitized response");
        assert_eq!(resp.headers[0].1, "[redacted]");
        assert!(!resp.body.contains(secret));
        assert!(!resp.body_preview.as_deref().unwrap_or("").contains(secret));

        let ev = &sanitized.events[0];
        assert!(!ev.data.as_deref().unwrap_or("").contains(secret));
        assert!(!ev.raw.as_deref().unwrap_or("").contains(secret));
        let decoded_ev_b64 = base64::engine::general_purpose::STANDARD
            .decode(ev.raw_base64.as_deref().expect("event raw_base64"))
            .expect("decode sanitized raw_base64");
        assert!(!String::from_utf8_lossy(&decoded_ev_b64).contains(secret));
    }

    #[test]
    fn port_recovery_is_reported_once_and_only_after_a_conflict() {
        let mut blocked = true;
        assert!(!port_recovered(&mut blocked, false, true), "still taken");
        assert!(port_recovered(&mut blocked, true, false));
        assert!(
            !port_recovered(&mut blocked, true, false),
            "ordinary restart"
        );
        assert!(
            !port_recovered(&mut blocked, false, false),
            "stopped by the user"
        );
        assert!(!port_recovered(&mut blocked, true, false));
    }

    #[test]
    fn sanitize_record_export_skips_base64_reencode_when_redaction_is_noop() {
        use base64::Engine as _;

        let raw_b64 = "cHJlc2VydmVkLW5vb3A=";
        let ev_b64 = "ZXZlbnQtbm9vcA==";
        let rec = CaptureRecord {
            id: "rec-noop".into(),
            kind: "request".into(),
            url: "https://example.test/public".into(),
            method: "POST".into(),
            state: "complete".into(),
            request: Some(HttpMessage {
                body: "plain body without secrets".into(),
                body_base64: raw_b64.into(),
                ..Default::default()
            }),
            events: vec![SseEvent {
                sequence: 1,
                raw: Some("data: ok\n\n".into()),
                raw_base64: Some(ev_b64.into()),
                ..Default::default()
            }],
            ..Default::default()
        };

        let noop = sanitize_record_export(&rec, &["secret-not-present"]);
        let noop_req = noop.request.as_ref().expect("noop request");
        assert_eq!(noop_req.body, "plain body without secrets");
        assert_eq!(noop_req.body_base64, raw_b64);
        assert_eq!(noop.events[0].raw_base64.as_deref(), Some(ev_b64));

        let mut changed_rec = rec;
        changed_rec.request.as_mut().unwrap().body = "token=secret-not-present".into();
        let changed = sanitize_record_export(&changed_rec, &["secret-not-present"]);
        let changed_req = changed.request.as_ref().expect("changed request");
        assert_eq!(changed_req.body, "token=[redacted]");
        assert_eq!(
            changed_req.body_base64,
            base64::engine::general_purpose::STANDARD.encode("token=[redacted]")
        );
    }
}
