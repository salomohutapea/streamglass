use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use streamglass_platform::applications::{
    ApplicationResolver, ApplicationResolverConfig, ApplicationSocket, ClientIdentity,
    ClientLookupInput, DeviceIdentity, FileIconProvider, SocketEndpoint, adb_reverse_targets,
    emulator_avd_name, parse_adb_devices, parse_application_sockets, simulator_device_directory,
    simulator_runtime_name,
};
use streamglass_platform::runner::testing::MockCommandRunner;
use streamglass_platform::runner::{CommandOutput, PlatformError};
use streamglass_platform::socket_owners::{
    SOCKET_FDINFO_SIZE, SocketOwnerSource, parse_tcp_socket_info,
};

fn sock_line(pid: u32, source: &str, destination: &str) -> String {
    format!("p{pid}\ncBrowser Helper\nf4\nn{source}->{destination}\nTST=ESTABLISHED\n")
}

struct MockIconProvider {
    calls: Arc<Mutex<Vec<String>>>,
    mode: IconMode,
}

#[derive(Clone)]
enum IconMode {
    Fixed(Option<String>),
    Hang,
}

impl FileIconProvider for MockIconProvider {
    fn file_icon(
        &self,
        bundle_path: &str,
    ) -> streamglass_platform::applications::BoxFuture<Option<String>> {
        self.calls.lock().push(bundle_path.to_string());
        let mode = self.mode.clone();
        Box::pin(async move {
            match mode {
                IconMode::Fixed(v) => v,
                IconMode::Hang => std::future::pending().await,
            }
        })
    }
}

#[derive(Clone)]
struct AppFixtureOpts {
    output_fn: Arc<dyn Fn() -> String + Send + Sync>,
    executable: String,
    fail: String,
    icon_mode: IconMode,
    icon_file: String,
    rendered_icon: String,
    interfaces: Vec<String>,
    ps: HashMap<String, String>,
    plist: HashMap<String, String>,
    files: HashMap<String, String>,
    adb: Option<String>,
    commands: HashMap<String, String>,
    hang_commands: bool,
    resolve_timeout: std::time::Duration,
    socket_source: Option<Arc<dyn SocketOwnerSource>>,
}

impl Default for AppFixtureOpts {
    fn default() -> Self {
        let default_out = format!(
            "{}{}",
            sock_line(42, "127.0.0.1:51234", "127.0.0.1:8080"),
            sock_line(9, "127.0.0.1:8080", "127.0.0.1:51234")
        );
        Self {
            output_fn: Arc::new(move || default_out.clone()),
            executable:
                "/Applications/Dia.app/Contents/Frameworks/Helper.app/Contents/MacOS/Helper".into(),
            fail: String::new(),
            icon_mode: IconMode::Fixed(Some("data:image/png;base64,aGVsbG8=".into())),
            icon_file: String::new(),
            rendered_icon: String::new(),
            interfaces: vec!["192.168.1.8".into()],
            ps: HashMap::new(),
            plist: HashMap::new(),
            files: HashMap::new(),
            adb: None,
            commands: HashMap::new(),
            hang_commands: false,
            resolve_timeout: std::time::Duration::from_secs(10),
            socket_source: None,
        }
    }
}

struct AppFixture {
    resolver: ApplicationResolver,
    runner: MockCommandRunner,
    icon_calls: Arc<Mutex<Vec<String>>>,
    clock: Arc<AtomicI64>,
}

impl AppFixture {
    fn new(opts: AppFixtureOpts) -> Self {
        let icon_calls = Arc::new(Mutex::new(Vec::new()));
        let clock = Arc::new(AtomicI64::new(1000));
        let opts_arc = Arc::new(opts);

        let runner = {
            let o = Arc::clone(&opts_arc);
            MockCommandRunner::new(move |file, args, _env| {
                let o = Arc::clone(&o);
                let file = file.to_string();
                let args = args.to_vec();
                async move {
                    if o.hang_commands {
                        return std::future::pending::<Result<CommandOutput, PlatformError>>()
                            .await;
                    }
                    if !o.fail.is_empty() && file.contains(&o.fail) {
                        return Err(PlatformError::Command("Unavailable".into()));
                    }
                    if file.ends_with("lsof") {
                        return Ok(CommandOutput::ok((o.output_fn)()));
                    }
                    if file.ends_with("/ps") {
                        if args.get(3).map(String::as_str) == Some("comm=") {
                            return Ok(CommandOutput::ok(o.executable.clone()));
                        }
                        if args.get(0).map(String::as_str) == Some("-axo") {
                            let key = "-axo".to_string();
                            return Ok(CommandOutput::ok(
                                o.ps.get(&key).cloned().unwrap_or_default(),
                            ));
                        }
                        let key = format!(
                            "{} {}",
                            args.get(1).map(String::as_str).unwrap_or(""),
                            args.get(3).map(String::as_str).unwrap_or("")
                        );
                        return Ok(CommandOutput::ok(
                            o.ps.get(&key).cloned().unwrap_or_default(),
                        ));
                    }
                    if o.adb.as_deref() == Some(file.as_str()) {
                        let key = args.join(" ");
                        if let Some(out) = o.commands.get(&key) {
                            return Ok(CommandOutput::ok(out.clone()));
                        }
                        return Err(PlatformError::Command("Unavailable".into()));
                    }
                    if let Some(a1) = args.get(1) {
                        if a1 == "Print :name" || a1 == "Print :runtime" {
                            let key = format!(
                                "{} {}",
                                args.get(2).map(String::as_str).unwrap_or(""),
                                &a1[7..]
                            );
                            return Ok(CommandOutput::ok(
                                o.plist.get(&key).cloned().unwrap_or_default(),
                            ));
                        }
                        if a1 == "Print :CFBundleDisplayName" {
                            return Ok(CommandOutput::ok("Dia"));
                        }
                        if a1 == "Print :CFBundleIdentifier" {
                            return Ok(CommandOutput::ok("company.thebrowser.dia"));
                        }
                        if a1 == "Print :CFBundleIconFile"
                            || a1 == "Print :CFBundleIcons:CFBundlePrimaryIcon:CFBundleIconFiles:0"
                        {
                            return Ok(CommandOutput::ok(o.icon_file.clone()));
                        }
                    }
                    if file.ends_with("/osascript") {
                        return Ok(CommandOutput::ok(o.rendered_icon.clone()));
                    }
                    Ok(CommandOutput::ok(""))
                }
            })
        };

        let files_map = opts_arc.files.clone();
        let adb_opt = opts_arc.adb.clone();
        let ifaces = opts_arc.interfaces.clone();
        let clk = Arc::clone(&clock);
        let cfg = ApplicationResolverConfig {
            proxy_port: 8080,
            platform: "darwin".into(),
            runner: Arc::new(runner.clone()),
            get_interface_addresses: Arc::new(move || ifaces.clone()),
            file_icon_provider: Some(Arc::new(MockIconProvider {
                calls: Arc::clone(&icon_calls),
                mode: opts_arc.icon_mode.clone(),
            })),
            find_adb: Arc::new(move || {
                let a = adb_opt.clone();
                Box::pin(async move { a })
            }),
            read_file: Arc::new(move |path: PathBuf| {
                let key = path.to_string_lossy().into_owned();
                let res = files_map.get(&key).cloned();
                Box::pin(async move {
                    res.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
                })
            }),
            environment: HashMap::new(),
            home: PathBuf::from("/Users/example"),
            now_ms: Arc::new(move || clk.load(Ordering::SeqCst)),
            resolve_timeout: opts_arc.resolve_timeout,
            socket_source: opts_arc.socket_source.clone(),
        };
        Self {
            resolver: ApplicationResolver::new(cfg),
            runner,
            icon_calls,
            clock,
        }
    }

    fn advance(&self) {
        self.clock.fetch_add(201, Ordering::SeqCst);
    }
}

fn client() -> ClientLookupInput {
    ClientLookupInput {
        client_host: "127.0.0.1".into(),
        client_port: 51234,
        proxy_port: None,
    }
}

#[test]
fn field_parser_preserves_outgoing_direction_ipv6_and_multiple_fds() {
    let input = format!(
        "{}{}p7\ncListener\nf3\nn*:8080\nTST=LISTEN\n",
        sock_line(42, "127.0.0.1:51234", "127.0.0.1:8080"),
        sock_line(9, "[::1]:8080", "[::1]:51234")
    );
    let parsed = parse_application_sockets(&input);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].source.host, "127.0.0.1");
    assert_eq!(parsed[0].source.port, 51234);
    assert_eq!(parsed[1].source.host, "::1");
    assert_eq!(parsed[1].source.port, 8080);
}

#[tokio::test]
async fn half_closed_emulator_socket_can_still_be_attributed_to_its_owner() {
    let output =
        sock_line(42, "127.0.0.1:51234", "127.0.0.1:8080").replace("ESTABLISHED", "FIN_WAIT_2");
    let mut ps = HashMap::new();
    ps.insert(
        "42 args=".into(),
        "/sdk/emulator/qemu-system-aarch64 -avd Emulator_1".into(),
    );
    let f = AppFixture::new(AppFixtureOpts {
        output_fn: Arc::new({
            let o = output.clone();
            move || o.clone()
        }),
        executable: "/sdk/emulator/qemu-system-aarch64".into(),
        ps,
        ..Default::default()
    });
    assert_eq!(
        f.resolver.resolve_client(client()).await.device.unwrap().id,
        "android-emulator:Emulator_1"
    );
    assert!(parse_application_sockets(&output.replace("FIN_WAIT_2", "TIME_WAIT")).is_empty());
}

#[tokio::test]
async fn exact_outgoing_tuple_selects_app_rather_than_proxy_and_maps_outer_bundle() {
    let f = AppFixture::new(AppFixtureOpts::default());
    let app = f.resolver.resolve(client()).await.unwrap();
    assert_eq!(app.id, "app:/Applications/Dia.app");
    assert_eq!(app.name, "Dia");
    assert_eq!(app.bundle_id.as_deref(), Some("company.thebrowser.dia"));
    assert_eq!(app.icon.as_deref(), Some("data:image/png;base64,aGVsbG8="));
    assert_eq!(app.pid, 42);
    assert_eq!(app.kind, "application");
    assert_eq!(app.platform.as_deref(), Some("mac"));

    let cmds = f.runner.commands();
    let ps = cmds.iter().find(|c| c.program.ends_with("/ps")).unwrap();
    assert_eq!(ps.args, vec!["-p", "42", "-o", "comm="]);
    let lsof = cmds.iter().find(|c| c.program.ends_with("/lsof")).unwrap();
    assert_eq!(lsof.args, vec!["-nP", "-iTCP:8080", "-FpcfnT"]);
    assert_eq!(f.icon_calls.lock().as_slice(), &["/Applications/Dia.app"]);
}

#[tokio::test]
async fn remote_peers_different_ports_nonlocal_dest_and_ambiguous_owners_stay_unknown() {
    let cases = [
        (
            sock_line(42, "10.15.9.2:51234", "127.0.0.1:8080"),
            ClientLookupInput {
                client_host: "10.15.9.2".into(),
                ..client()
            },
        ),
        (
            sock_line(42, "127.0.0.1:51234", "127.0.0.1:8080"),
            ClientLookupInput {
                client_port: 1234,
                ..client()
            },
        ),
        (sock_line(42, "127.0.0.1:51234", "10.15.9.2:8080"), client()),
        (
            format!(
                "{}{}",
                sock_line(42, "127.0.0.1:51234", "127.0.0.1:8080"),
                sock_line(43, "127.0.0.1:51234", "127.0.0.1:8080")
            ),
            client(),
        ),
    ];
    for (out, peer) in cases {
        let f = AppFixture::new(AppFixtureOpts {
            output_fn: Arc::new(move || out.clone()),
            ..Default::default()
        });
        assert!(f.resolver.resolve(peer).await.is_none());
    }

    let lan_out = sock_line(42, "192.168.1.8:51234", "127.0.0.1:8080");
    let f = AppFixture::new(AppFixtureOpts {
        output_fn: Arc::new(move || lan_out.clone()),
        ..Default::default()
    });
    assert!(f.resolver.is_local_host("::ffff:127.0.0.1"));
    assert!(f.resolver.is_local_host("::ffff:7f00:1"));
    assert!(!f.resolver.is_local_host("10.15.9.2"));
    assert_eq!(
        f.resolver
            .resolve(ClientLookupInput {
                client_host: "192.168.1.8".into(),
                ..client()
            })
            .await
            .unwrap()
            .pid,
        42
    );
}

#[tokio::test]
async fn simulator_attribution_is_explicit_and_device_relays_never_pretend_to_be_apps() {
    let sim = AppFixture::new(AppFixtureOpts {
        executable:
            "/Users/user/Library/Developer/CoreSimulator/Devices/DEVICE/data/Containers/Bundle/Application/ID/SampleApp.app/SampleApp"
                .into(),
        ..Default::default()
    });
    assert_eq!(
        sim.resolver
            .resolve(client())
            .await
            .unwrap()
            .platform
            .as_deref(),
        Some("iosSimulator")
    );
    assert!(sim.runner.commands().iter().any(|c| {
        c.program.ends_with("PlistBuddy")
            && c.args
                .get(2)
                .is_some_and(|p| p.ends_with("/SampleApp.app/Info.plist"))
    }));

    for exe in [
        "/opt/android/platform-tools/adb",
        "/opt/android/emulator/emulator",
        "/opt/android/emulator/qemu-system-aarch64",
    ] {
        let f = AppFixture::new(AppFixtureOpts {
            executable: exe.into(),
            ..Default::default()
        });
        assert!(f.resolver.resolve(client()).await.is_none());
    }
}

#[tokio::test]
async fn concurrent_lookups_share_work_and_next_snapshot_observes_pid_churn() {
    let pid = Arc::new(std::sync::atomic::AtomicU32::new(42));
    let pid_cl = Arc::clone(&pid);
    let f = Arc::new(AppFixture::new(AppFixtureOpts {
        output_fn: Arc::new(move || {
            let p = pid_cl.load(Ordering::SeqCst);
            sock_line(p, "127.0.0.1:51234", "127.0.0.1:8080")
        }),
        ..Default::default()
    }));

    let mut handles = Vec::new();
    for _ in 0..20 {
        let f_cl = Arc::clone(&f);
        handles.push(tokio::spawn(async move {
            f_cl.resolver.resolve(client()).await
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.program.ends_with("/lsof"))
            .count(),
        1
    );
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.program.ends_with("/ps"))
            .count(),
        1
    );

    pid.store(43, Ordering::SeqCst);
    f.advance();
    assert_eq!(f.resolver.resolve(client()).await.unwrap().pid, 43);
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.program.ends_with("/ps"))
            .count(),
        2
    );
    assert_eq!(f.icon_calls.lock().len(), 1);
}

#[tokio::test]
async fn a_connection_missing_from_an_in_flight_snapshot_retries_for_its_simulator() {
    use std::future::{Future as _, poll_fn};
    use std::sync::atomic::AtomicUsize;
    use std::task::Poll;
    use tokio::sync::Notify;

    const UDID: &str = "01234567-89AB-CDEF-0123-456789ABCDEF";
    let snapshot_started = Arc::new(Notify::new());
    let enable_first_result = Arc::new(Notify::new());
    let scans = Arc::new(AtomicUsize::new(0));
    let runner = MockCommandRunner::new({
        let snapshot_started = Arc::clone(&snapshot_started);
        let enable_first_result = Arc::clone(&enable_first_result);
        let scans = Arc::clone(&scans);
        move |command, _, _| {
            let is_snapshot = command.ends_with("/lsof");
            let is_process = command.ends_with("/ps");
            let snapshot_started = Arc::clone(&snapshot_started);
            let enable_first_result = Arc::clone(&enable_first_result);
            let scans = Arc::clone(&scans);
            async move {
                if is_snapshot {
                    let peer = if scans.fetch_add(1, Ordering::SeqCst) == 0 {
                        snapshot_started.notify_one();
                        enable_first_result.notified().await;
                        "127.0.0.1:51234"
                    } else {
                        "127.0.0.1:51235"
                    };
                    return Ok(CommandOutput::ok(sock_line(42, peer, "127.0.0.1:8080")));
                }
                if is_process {
                    return Ok(CommandOutput::ok(format!(
                        "/Users/example/Library/Developer/CoreSimulator/Devices/{UDID}/client"
                    )));
                }
                Ok(CommandOutput::ok(""))
            }
        }
    });
    let mut config = ApplicationResolverConfig::with_defaults(8080, Arc::new(runner));
    config.platform = "darwin".into();
    let resolver = Arc::new(ApplicationResolver::new(config));
    let first = {
        let resolver = Arc::clone(&resolver);
        tokio::spawn(async move { resolver.resolve_client(client()).await })
    };
    snapshot_started.notified().await;
    let second = resolver.resolve_client(ClientLookupInput {
        client_port: 51235,
        ..client()
    });
    tokio::pin!(second);
    poll_fn(|cx| {
        assert!(
            second.as_mut().poll(cx).is_pending(),
            "second lookup must await the first scan"
        );
        Poll::Ready(())
    })
    .await;
    enable_first_result.notify_one();
    assert!(first.await.expect("first lookup").device.is_some());
    let device = second.await.device.expect("device from refreshed scan");
    assert_eq!(device.id, format!("ios-simulator:{UDID}"));
    assert_eq!(scans.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn closed_sockets_and_unavailable_tools_degrade_and_icons_are_constrained() {
    for opts in [
        AppFixtureOpts {
            output_fn: Arc::new(String::new),
            ..Default::default()
        },
        AppFixtureOpts {
            fail: "lsof".into(),
            ..Default::default()
        },
        AppFixtureOpts {
            fail: "/ps".into(),
            ..Default::default()
        },
        AppFixtureOpts {
            executable: String::new(),
            ..Default::default()
        },
    ] {
        assert!(
            AppFixture::new(opts)
                .resolver
                .resolve(client())
                .await
                .is_none()
        );
    }

    let huge = format!("data:image/png;base64,{}", "a".repeat(150_000));
    for icon in [
        "https://example.com/icon.png".to_string(),
        "data:image/svg+xml;base64,PHN2Zz4=".to_string(),
        huge,
    ] {
        let f = AppFixture::new(AppFixtureOpts {
            icon_mode: IconMode::Fixed(Some(icon)),
            ..Default::default()
        });
        assert!(f.resolver.resolve(client()).await.unwrap().icon.is_none());
    }

    let proc_app = AppFixture::new(AppFixtureOpts {
        executable: "/usr/bin/curl".into(),
        ..Default::default()
    })
    .resolver
    .resolve(client())
    .await
    .unwrap();
    assert_eq!(proc_app.id, "process:/usr/bin/curl");
    assert_eq!(proc_app.name, "curl");
    assert_eq!(proc_app.kind, "process");

    assert_eq!(
        AppFixture::new(AppFixtureOpts {
            executable: "node".into(),
            ..Default::default()
        })
        .resolver
        .resolve(client())
        .await
        .unwrap()
        .name,
        "node"
    );
}

#[tokio::test]
async fn cached_miss_refreshes_once_for_concurrent_new_connections() {
    let output = Arc::new(Mutex::new(sock_line(
        42,
        "127.0.0.1:51234",
        "127.0.0.1:8080",
    )));
    let out_cl = Arc::clone(&output);
    let f = Arc::new(AppFixture::new(AppFixtureOpts {
        output_fn: Arc::new(move || out_cl.lock().clone()),
        ..Default::default()
    }));

    assert_eq!(f.resolver.resolve(client()).await.unwrap().pid, 42);
    output
        .lock()
        .push_str(&sock_line(43, "127.0.0.1:51235", "127.0.0.1:8080"));

    let mut handles = Vec::new();
    for _ in 0..20 {
        let f_cl = Arc::clone(&f);
        handles.push(tokio::spawn(async move {
            f_cl.resolver
                .resolve(ClientLookupInput {
                    client_port: 51235,
                    ..client()
                })
                .await
        }));
    }
    for h in handles {
        assert_eq!(h.await.unwrap().unwrap().pid, 43);
    }
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.program.ends_with("/lsof"))
            .count(),
        2
    );
}

#[tokio::test]
async fn hanging_icon_provider_cannot_hold_up_application_attribution() {
    let f = AppFixture::new(AppFixtureOpts {
        icon_mode: IconMode::Hang,
        ..Default::default()
    });
    let started = std::time::Instant::now();
    let app = f.resolver.resolve(client()).await.unwrap();
    assert_eq!(app.name, "Dia");
    assert!(app.icon.is_none());
    assert!(started.elapsed() < std::time::Duration::from_millis(1500));
    f.resolver.resolve(client()).await;
    assert_eq!(f.icon_calls.lock().len(), 1);
}

#[tokio::test]
async fn complete_lookup_has_deadline_even_when_runner_never_settles() {
    let f = AppFixture::new(AppFixtureOpts {
        hang_commands: true,
        resolve_timeout: std::time::Duration::from_millis(50),
        ..Default::default()
    });
    assert!(f.resolver.resolve(client()).await.is_none());
}

#[tokio::test]
async fn bundle_declared_icon_assets_take_precedence_over_generic_file_icons() {
    let mac = AppFixture::new(AppFixtureOpts {
        icon_file: "app.icns".into(),
        rendered_icon: "aWNvbg==".into(),
        ..Default::default()
    });
    assert_eq!(
        mac.resolver
            .resolve(client())
            .await
            .unwrap()
            .icon
            .as_deref(),
        Some("data:image/png;base64,aWNvbg==")
    );
    assert!(mac.icon_calls.lock().is_empty());
    assert!(mac.runner.commands().iter().any(|c| {
        c.program.ends_with("/osascript")
            && c.args
                .contains(&"/Applications/Dia.app/Contents/Resources/app.icns".to_string())
    }));

    let sim = AppFixture::new(AppFixtureOpts {
        executable:
            "/Users/user/Library/Developer/CoreSimulator/Devices/ID/SampleApp.app/SampleApp".into(),
        icon_file: "AppIcon-Staging60x60".into(),
        rendered_icon: "c2lt".into(),
        ..Default::default()
    });
    assert_eq!(
        sim.resolver
            .resolve(client())
            .await
            .unwrap()
            .icon
            .as_deref(),
        Some("data:image/png;base64,c2lt")
    );
    assert!(sim.runner.commands().iter().any(|c| {
        c.program.ends_with("/osascript")
            && c.args
                .iter()
                .any(|v| v.ends_with("/SampleApp.app/AppIcon-Staging60x60@2x.png"))
    }));
}

#[tokio::test]
async fn invalid_bundle_icon_paths_are_ignored_and_failed_render_falls_back() {
    for icon_file in [
        "../outside.icns",
        "/outside.icns",
        "bad\nicon",
        "bad\0icon",
        "code.js",
        "",
    ] {
        let f = AppFixture::new(AppFixtureOpts {
            icon_file: icon_file.into(),
            rendered_icon: "c2lt".into(),
            ..Default::default()
        });
        assert_eq!(
            f.resolver.resolve(client()).await.unwrap().icon.as_deref(),
            Some("data:image/png;base64,aGVsbG8=")
        );
        assert!(
            !f.runner
                .commands()
                .iter()
                .any(|c| c.program.ends_with("/osascript"))
        );
    }

    let f = AppFixture::new(AppFixtureOpts {
        icon_file: "app.icns".into(),
        fail: "/osascript".into(),
        ..Default::default()
    });
    assert_eq!(
        f.resolver.resolve(client()).await.unwrap().icon.as_deref(),
        Some("data:image/png;base64,aGVsbG8=")
    );
}

#[tokio::test]
async fn stored_app_icons_resolve_without_live_process_and_reject_non_bundle_ids() {
    let f = AppFixture::new(AppFixtureOpts {
        icon_file: "app.icns".into(),
        rendered_icon: "aWNvbg==".into(),
        ..Default::default()
    });
    let resolved = f
        .resolver
        .resolve_icon("app:/Applications/Dia.app")
        .await
        .unwrap();
    assert_eq!(resolved.id, "app:/Applications/Dia.app");
    assert_eq!(
        resolved.icon.as_deref(),
        Some("data:image/png;base64,aWNvbg==")
    );
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/lsof") || c.program.ends_with("/ps"))
    );

    for bad in [
        "process:/bin/curl",
        "app:relative.app",
        "app:/Applications/../Outside.app",
        "app:/etc/passwd",
        "app:/Bad\0.app",
    ] {
        assert!(f.resolver.resolve_icon(bad).await.is_none(), "{bad}");
    }
}

const UDID: &str = "00000000-0000-4000-8000-000000000001";

#[test]
fn device_helpers_parse_simulator_folders_runtimes_avds_and_adb_output() {
    let device_dir = format!("/Users/example/Library/Developer/CoreSimulator/Devices/{UDID}");
    let found = simulator_device_directory(&format!(
        "{device_dir}/data/Containers/Bundle/Application/X/App.app/App"
    ))
    .unwrap();
    assert_eq!(found.directory, device_dir);
    assert_eq!(found.udid, UDID);

    assert_eq!(
        simulator_device_directory(&format!(
            "/Users/example/Library/Developer/XCTestDevices/{UDID}/data/var/run/launchd_bootstrap.plist"
        ))
        .unwrap()
        .udid,
        UDID
    );

    for bad in [
        "/Users/example/Library/Developer/CoreSimulator/Devices/DEVICE/App.app/App".into(),
        format!("relative/CoreSimulator/Devices/{UDID}/x"),
        format!("/a/../CoreSimulator/Devices/{UDID}/x"),
    ] {
        assert!(simulator_device_directory(&bad).is_none());
    }

    assert_eq!(
        simulator_runtime_name("com.apple.CoreSimulator.SimRuntime.iOS-18-0").as_deref(),
        Some("iOS 18.0")
    );
    assert_eq!(
        simulator_runtime_name("com.apple.CoreSimulator.SimRuntime.watchOS-11-2-1").as_deref(),
        Some("watchOS 11.2.1")
    );
    assert!(simulator_runtime_name("garbage").is_none());

    assert_eq!(
        emulator_avd_name("/opt/sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64 -netdelay none -avd Example_Phone_API_35 -port 5554").as_deref(),
        Some("Example_Phone_API_35")
    );
    assert_eq!(
        emulator_avd_name("/opt/sdk/emulator/emulator @Example_Tablet").as_deref(),
        Some("Example_Tablet")
    );
    for bad in [
        "/opt/qemu-system-aarch64 -port 5554",
        "/opt/qemu -avd ../escape",
        "/opt/qemu -avd bad/name",
    ] {
        assert!(emulator_avd_name(bad).is_none());
    }

    let parsed_adb = parse_adb_devices(
        "List of devices attached\nemulator-5554 device product:sdk model:sdk_gphone64 device:emu64a transport_id:1\nEXAMPLE01 unauthorized usb:1\nEXAMPLE02 device usb:2 model:Example_Phone transport_id:2\nbad;serial device\n",
    );
    assert_eq!(parsed_adb.len(), 2);
    assert_eq!(parsed_adb[0].serial, "emulator-5554");
    assert_eq!(parsed_adb[0].model.as_deref(), Some("sdk gphone64"));
    assert_eq!(parsed_adb[1].serial, "EXAMPLE02");
    assert_eq!(parsed_adb[1].model.as_deref(), Some("Example Phone"));

    assert!(adb_reverse_targets("EXAMPLE02 tcp:8080 tcp:8080\n", 8080));
    assert!(!adb_reverse_targets("EXAMPLE02 tcp:8081 tcp:8081\n", 8080));
}

#[tokio::test]
async fn mac_apps_and_processes_carry_no_device() {
    assert!(
        AppFixture::new(AppFixtureOpts::default())
            .resolver
            .resolve_client(client())
            .await
            .device
            .is_none()
    );
    let proc_res = AppFixture::new(AppFixtureOpts {
        executable: "/usr/bin/curl".into(),
        ..Default::default()
    })
    .resolver
    .resolve_client(client())
    .await;
    assert_eq!(proc_res.application.unwrap().id, "process:/usr/bin/curl");
    assert!(proc_res.device.is_none());

    let empty_res = AppFixture::new(AppFixtureOpts {
        output_fn: Arc::new(String::new),
        ..Default::default()
    })
    .resolver
    .resolve_client(client())
    .await;
    assert_eq!(
        empty_res,
        ClientIdentity {
            application: None,
            device: None
        }
    );
}

#[tokio::test]
async fn simulator_apps_name_their_simulator_from_device_folder() {
    let device_dir = format!("/Users/example/Library/Developer/CoreSimulator/Devices/{UDID}");
    let mut plist = HashMap::new();
    plist.insert(
        format!("{device_dir}/device.plist name"),
        "iPhone Example".into(),
    );
    plist.insert(
        format!("{device_dir}/device.plist runtime"),
        "com.apple.CoreSimulator.SimRuntime.iOS-18-0".into(),
    );

    let f = AppFixture::new(AppFixtureOpts {
        executable: format!(
            "{device_dir}/data/Containers/Bundle/Application/X/SampleApp.app/SampleApp"
        ),
        plist,
        ..Default::default()
    });
    let ident = f.resolver.resolve_client(client()).await;
    assert_eq!(
        ident.application.as_ref().unwrap().platform.as_deref(),
        Some("iosSimulator")
    );
    assert_eq!(
        ident.device,
        Some(DeviceIdentity {
            id: format!("ios-simulator:{UDID}"),
            name: "iPhone Example (iOS 18.0)".into(),
            kind: "iosSimulator".into(),
            platform: "ios".into(),
        })
    );
    assert_eq!(f.resolver.resolve(client()).await.unwrap().name, "Dia");
}

#[tokio::test]
async fn simulator_apps_keep_one_identity_across_reinstalls() {
    let device_dir = format!("/Users/example/Library/Developer/CoreSimulator/Devices/{UDID}");
    let first_exe = format!(
        "{device_dir}/data/Containers/Bundle/Application/INSTALL-1/SampleApp.app/SampleApp"
    );
    let second_exe = format!(
        "{device_dir}/data/Containers/Bundle/Application/INSTALL-2/SampleApp.app/SampleApp"
    );

    let first = AppFixture::new(AppFixtureOpts {
        executable: first_exe,
        ..Default::default()
    });
    let first_app = first.resolver.resolve(client()).await.unwrap();
    assert_eq!(first_app.id, "app:ios-simulator:company.thebrowser.dia");
    let icon = first.resolver.resolve_icon(&first_app.id).await;
    assert_eq!(
        icon.and_then(|r| r.icon),
        Some("data:image/png;base64,aGVsbG8=".into())
    );

    let second = AppFixture::new(AppFixtureOpts {
        executable: second_exe,
        ..Default::default()
    });
    let second_app = second.resolver.resolve(client()).await.unwrap();
    assert_eq!(second_app.id, first_app.id);

    // Without a bundle identifier, simulator apps fall back to their bundle path.
    let no_bundle_id = AppFixture::new(AppFixtureOpts {
        executable: format!(
            "{device_dir}/data/Containers/Bundle/Application/INSTALL-3/SampleApp.app/SampleApp"
        ),
        fail: "PlistBuddy".into(),
        ..Default::default()
    });
    let fallback_app = no_bundle_id.resolver.resolve(client()).await.unwrap();
    assert_eq!(
        fallback_app.id,
        format!("app:{device_dir}/data/Containers/Bundle/Application/INSTALL-3/SampleApp.app")
    );
}

#[tokio::test]
async fn simulator_runtime_processes_find_simulator_via_launchd_sim_parent() {
    let device_dir = format!("/Users/example/Library/Developer/CoreSimulator/Devices/{UDID}");
    let runtime = "/Library/Developer/CoreSimulator/Volumes/iOS_X/Library/Developer/CoreSimulator/Profiles/Runtimes/iOS 18.0.simruntime/Contents/Resources/RuntimeRoot/System/Library/Frameworks/WebKit.framework/XPCServices/com.apple.WebKit.Networking.xpc/com.apple.WebKit.Networking";
    let mut plist = HashMap::new();
    plist.insert(
        format!("{device_dir}/device.plist name"),
        "iPhone Example".into(),
    );
    plist.insert(
        format!("{device_dir}/device.plist runtime"),
        "com.apple.CoreSimulator.SimRuntime.iOS-18-0".into(),
    );
    let mut ps = HashMap::new();
    ps.insert("42 ppid=".into(), "700".into());
    ps.insert(
        "700 args=".into(),
        format!("/Library/Developer/PrivateFrameworks/CoreSimulator.framework/Resources/bin/launchd_sim {device_dir}/data/var/run/launchd_bootstrap.plist"),
    );

    let f = AppFixture::new(AppFixtureOpts {
        executable: runtime.into(),
        plist,
        ps,
        ..Default::default()
    });
    assert_eq!(
        f.resolver.resolve_client(client()).await.device.unwrap().id,
        format!("ios-simulator:{UDID}")
    );

    let mut orphan_ps = HashMap::new();
    orphan_ps.insert("42 ppid=".into(), "1".into());
    let orphan = AppFixture::new(AppFixtureOpts {
        executable: runtime.into(),
        ps: orphan_ps,
        ..Default::default()
    });
    assert_eq!(
        orphan
            .resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "ios-simulator:unknown"
    );
}

#[tokio::test]
async fn emulator_relays_name_the_avd_without_pretending_to_be_an_app() {
    let qemu = "/opt/sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64";
    let mut ps = HashMap::new();
    ps.insert(
        "42 args=".into(),
        format!("{qemu} -netdelay none -avd Example_Phone_API_35 -port 5554"),
    );
    let mut files = HashMap::new();
    files.insert(
        "/Users/example/.android/avd/Example_Phone_API_35.avd/config.ini".into(),
        "hw.ramSize=2048\navd.ini.displayname=Example Phone API 35\n".into(),
    );
    let named = AppFixture::new(AppFixtureOpts {
        executable: qemu.into(),
        ps: ps.clone(),
        files,
        ..Default::default()
    });
    let res = named.resolver.resolve_client(client()).await;
    assert!(res.application.is_none());
    assert_eq!(
        res.device.unwrap(),
        DeviceIdentity {
            id: "android-emulator:Example_Phone_API_35".into(),
            name: "Example Phone API 35".into(),
            kind: "androidEmulator".into(),
            platform: "android".into(),
        }
    );
    assert!(named.resolver.resolve(client()).await.is_none());

    let no_ini = AppFixture::new(AppFixtureOpts {
        executable: qemu.into(),
        ps,
        ..Default::default()
    });
    assert_eq!(
        no_ini
            .resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .name,
        "Example Phone API 35"
    );

    let unknown = AppFixture::new(AppFixtureOpts {
        executable: qemu.into(),
        ..Default::default()
    });
    assert_eq!(
        unknown
            .resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "android-emulator:unknown"
    );
}

#[tokio::test]
async fn shared_netsimd_relay_names_emulator_only_when_one_avd_is_running() {
    let netsimd = "/opt/sdk/emulator/netsimd";
    let qemu = "/opt/sdk/emulator/qemu/darwin-aarch64/qemu-system-aarch64-headless";

    let mut ps_single = HashMap::new();
    ps_single.insert(
        "-axo".into(),
        format!("  42 {netsimd}\n  700 {qemu}\n  701 /usr/bin/login"),
    );
    ps_single.insert(
        "700 args=".into(),
        format!("{qemu} -avd Example_Phone_API_35 -port 5554"),
    );
    let single = AppFixture::new(AppFixtureOpts {
        executable: netsimd.into(),
        ps: ps_single,
        ..Default::default()
    });
    let res = single.resolver.resolve_client(client()).await;
    assert!(res.application.is_none());
    assert_eq!(
        res.device.unwrap().id,
        "android-emulator:Example_Phone_API_35"
    );

    let mut ps_two = HashMap::new();
    ps_two.insert("-axo".into(), format!("  700 {qemu}\n  800 {qemu}"));
    ps_two.insert(
        "700 args=".into(),
        format!("{qemu} -avd Example_Phone_API_35"),
    );
    ps_two.insert("800 args=".into(), format!("{qemu} -avd Example_Tablet"));
    let two = AppFixture::new(AppFixtureOpts {
        executable: netsimd.into(),
        ps: ps_two,
        ..Default::default()
    });
    assert_eq!(
        two.resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "android-emulator:unknown"
    );

    let none = AppFixture::new(AppFixtureOpts {
        executable: netsimd.into(),
        ..Default::default()
    });
    assert_eq!(
        none.resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "android-emulator:unknown"
    );
}

#[tokio::test]
async fn adb_reverse_attributes_to_the_one_device_reversing_the_proxy_port() {
    let adb = "/opt/sdk/platform-tools/adb";
    let listing = "List of devices attached\nemulator-5554 device model:sdk_gphone64\nEXAMPLE02 device usb:2 model:Example_Phone\n";

    let mut cmds_phone = HashMap::new();
    cmds_phone.insert("devices -l".into(), listing.into());
    cmds_phone.insert("-s emulator-5554 reverse --list".into(), "".into());
    cmds_phone.insert(
        "-s EXAMPLE02 reverse --list".into(),
        "EXAMPLE02 tcp:8080 tcp:8080".into(),
    );
    let phone = AppFixture::new(AppFixtureOpts {
        executable: adb.into(),
        adb: Some(adb.into()),
        commands: cmds_phone,
        ..Default::default()
    });
    let res = phone.resolver.resolve_client(client()).await;
    assert!(res.application.is_none());
    assert_eq!(
        res.device.unwrap(),
        DeviceIdentity {
            id: "android-device:EXAMPLE02".into(),
            name: "Example Phone".into(),
            kind: "androidDevice".into(),
            platform: "android".into(),
        }
    );

    let mut cmds_emu = HashMap::new();
    cmds_emu.insert("devices -l".into(), listing.into());
    cmds_emu.insert(
        "-s emulator-5554 reverse --list".into(),
        "host-1 tcp:8080 tcp:8080".into(),
    );
    cmds_emu.insert("-s EXAMPLE02 reverse --list".into(), "".into());
    cmds_emu.insert(
        "-s emulator-5554 emu avd name".into(),
        "Example_Phone_API_35\nOK".into(),
    );
    let emulator = AppFixture::new(AppFixtureOpts {
        executable: adb.into(),
        adb: Some(adb.into()),
        commands: cmds_emu,
        ..Default::default()
    });
    assert_eq!(
        emulator
            .resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "android-emulator:Example_Phone_API_35"
    );

    let mut cmds_both = HashMap::new();
    cmds_both.insert("devices -l".into(), listing.into());
    cmds_both.insert(
        "-s emulator-5554 reverse --list".into(),
        "host-1 tcp:8080 tcp:8080".into(),
    );
    cmds_both.insert(
        "-s EXAMPLE02 reverse --list".into(),
        "EXAMPLE02 tcp:8080 tcp:8080".into(),
    );
    let both = AppFixture::new(AppFixtureOpts {
        executable: adb.into(),
        adb: Some(adb.into()),
        commands: cmds_both,
        ..Default::default()
    });
    assert_eq!(
        both.resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "android-device:adb"
    );

    let missing = AppFixture::new(AppFixtureOpts {
        executable: adb.into(),
        adb: None,
        ..Default::default()
    });
    assert_eq!(
        missing
            .resolver
            .resolve_client(client())
            .await
            .device
            .unwrap()
            .id,
        "android-device:adb"
    );
    assert!(!missing.runner.commands().iter().any(|c| c.program == adb));
}

#[tokio::test]
async fn macos_rust_os_constant_resolves_local_app() {
    let runner = MockCommandRunner::from_sync(|file, args, _env| {
        if file.ends_with("lsof") {
            return Ok(CommandOutput::ok(sock_line(
                42,
                "127.0.0.1:51234",
                "127.0.0.1:8080",
            )));
        }
        if file.ends_with("/ps") && args.get(3).map(String::as_str) == Some("comm=") {
            return Ok(CommandOutput::ok(
                "/Applications/Dia.app/Contents/MacOS/Dia",
            ));
        }
        if file.ends_with("/PlistBuddy") {
            match args.get(1).map(String::as_str) {
                Some("Print :CFBundleDisplayName") => return Ok(CommandOutput::ok("Dia")),
                Some("Print :CFBundleIdentifier") => {
                    return Ok(CommandOutput::ok("company.thebrowser.dia"));
                }
                _ => return Ok(CommandOutput::ok("")),
            }
        }
        Err(PlatformError::Command("Unavailable".into()))
    });

    let mut cfg = ApplicationResolverConfig::with_defaults(8080, Arc::new(runner));
    cfg.platform = "macos".into();
    cfg.find_adb = Arc::new(|| Box::pin(async { None }));
    cfg.file_icon_provider = Some(Arc::new(MockIconProvider {
        calls: Arc::new(Mutex::new(Vec::new())),
        mode: IconMode::Fixed(None),
    }));
    let resolver = ApplicationResolver::new(cfg);

    let app = resolver.resolve(client()).await.unwrap();
    assert_eq!(app.id, "app:/Applications/Dia.app");
    assert_eq!(app.name, "Dia");
    assert_eq!(app.platform.as_deref(), Some("mac"));
}

/// Synthetic `struct socket_fdinfo` buffer for an IPv4 or IPv6 TCP socket.
fn socket_fdinfo(local: (&str, u16), foreign: (&str, u16), state: i32) -> Vec<u8> {
    let mut buf = vec![0u8; SOCKET_FDINFO_SIZE];
    buf[256..260].copy_from_slice(&2i32.to_ne_bytes());
    buf[264..266].copy_from_slice(&foreign.1.to_be_bytes());
    buf[268..270].copy_from_slice(&local.1.to_be_bytes());
    let write_addr = |buf: &mut Vec<u8>, offset: usize, host: &str| -> u8 {
        match host.parse::<std::net::IpAddr>().unwrap() {
            std::net::IpAddr::V4(v4) => {
                buf[offset + 12..offset + 16].copy_from_slice(&v4.octets());
                1
            }
            std::net::IpAddr::V6(v6) => {
                buf[offset..offset + 16].copy_from_slice(&v6.octets());
                2
            }
        }
    };
    let vflag = write_addr(&mut buf, 296, foreign.0);
    write_addr(&mut buf, 312, local.0);
    buf[288] = vflag;
    buf[344..348].copy_from_slice(&state.to_ne_bytes());
    buf
}

#[test]
fn native_socket_info_decodes_tcp_endpoints_and_skips_unusable_sockets() {
    let (local, foreign) =
        parse_tcp_socket_info(&socket_fdinfo(("127.0.0.1", 51234), ("127.0.0.1", 8080), 4))
            .unwrap();
    assert_eq!(
        (
            local.host.as_str(),
            local.port,
            foreign.host.as_str(),
            foreign.port
        ),
        ("127.0.0.1", 51234, "127.0.0.1", 8080)
    );
    let (local, _) =
        parse_tcp_socket_info(&socket_fdinfo(("::1", 51235), ("::1", 8080), 9)).unwrap();
    assert_eq!(local.host, "::1");

    // Listening, TIME_WAIT, non-TCP, and truncated buffers are not attributable.
    assert!(
        parse_tcp_socket_info(&socket_fdinfo(("127.0.0.1", 8080), ("0.0.0.0", 1), 1)).is_none()
    );
    assert!(
        parse_tcp_socket_info(&socket_fdinfo(("127.0.0.1", 1), ("127.0.0.1", 8080), 10)).is_none()
    );
    let mut udp = socket_fdinfo(("127.0.0.1", 1), ("127.0.0.1", 8080), 4);
    udp[256..260].copy_from_slice(&1i32.to_ne_bytes());
    assert!(parse_tcp_socket_info(&udp).is_none());
    assert!(parse_tcp_socket_info(&[0u8; 64]).is_none());
}

#[derive(Default)]
struct MockSocketSource {
    sockets: Mutex<Vec<ApplicationSocket>>,
    scans: Mutex<Vec<Option<Vec<u32>>>>,
}

impl SocketOwnerSource for MockSocketSource {
    fn sockets(&self, port: u16, pids: Option<&[u32]>) -> Option<Vec<ApplicationSocket>> {
        self.scans.lock().push(pids.map(<[u32]>::to_vec));
        Some(
            self.sockets
                .lock()
                .iter()
                .filter(|s| s.destination.port == port)
                .filter(|s| pids.is_none_or(|list| list.contains(&s.pid)))
                .cloned()
                .collect(),
        )
    }
}

fn native_socket(pid: u32, client_port: u16) -> ApplicationSocket {
    ApplicationSocket {
        pid,
        command: String::new(),
        source: SocketEndpoint {
            host: "127.0.0.1".into(),
            port: client_port,
        },
        destination: SocketEndpoint {
            host: "127.0.0.1".into(),
            port: 8080,
        },
    }
}

#[tokio::test]
async fn native_socket_scan_attributes_without_lsof_and_checks_recent_owners_first() {
    let source = Arc::new(MockSocketSource::default());
    source.sockets.lock().push(native_socket(42, 51234));
    let f = AppFixture::new(AppFixtureOpts {
        socket_source: Some(Arc::clone(&source) as Arc<dyn SocketOwnerSource>),
        ..AppFixtureOpts::default()
    });

    let app = f.resolver.resolve(client()).await.unwrap();
    assert_eq!(
        (app.id.as_str(), app.pid),
        ("app:/Applications/Dia.app", 42)
    );

    // A later connection from the same process is found by scanning only that PID.
    source.sockets.lock().push(native_socket(42, 51240));
    let next = ClientLookupInput {
        client_port: 51240,
        ..client()
    };
    assert_eq!(f.resolver.resolve(next).await.unwrap().pid, 42);

    assert_eq!(source.scans.lock().as_slice(), &[None, Some(vec![42])]);
    let cmds = f.runner.commands();
    assert!(!cmds.iter().any(|c| c.program.ends_with("/lsof")));
    // The owner identity is reused instead of running `ps` for every connection.
    assert_eq!(
        cmds.iter().filter(|c| c.program.ends_with("/ps")).count(),
        1
    );
}

#[tokio::test]
async fn native_socket_scan_falls_back_to_lsof_when_it_finds_no_unique_owner() {
    let source = Arc::new(MockSocketSource::default());
    // Two processes share the client socket, so the native result is ambiguous.
    source.sockets.lock().push(native_socket(42, 51234));
    source.sockets.lock().push(native_socket(43, 51234));
    let f = AppFixture::new(AppFixtureOpts {
        socket_source: Some(Arc::clone(&source) as Arc<dyn SocketOwnerSource>),
        ..AppFixtureOpts::default()
    });

    let app = f.resolver.resolve(client()).await.unwrap();
    assert_eq!(app.pid, 42);
    assert!(
        f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/lsof"))
    );
}

/// Exercises the real `libproc` calls: this test process opens a loopback connection and the
/// scanner must report it with the correct owner, endpoints and direction.
#[cfg(target_os = "macos")]
#[test]
fn libproc_scan_finds_a_live_loopback_client_socket() {
    use streamglass_platform::socket_owners::LibprocSocketSource;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_port = listener.local_addr().unwrap().port();
    let client = std::net::TcpStream::connect(("127.0.0.1", proxy_port)).unwrap();
    let (_accepted, _) = listener.accept().unwrap();
    let client_port = client.local_addr().unwrap().port();
    let pid = std::process::id();

    let find = |pids: Option<&[u32]>| {
        LibprocSocketSource
            .sockets(proxy_port, pids)
            .expect("libproc scan available on macOS")
            .into_iter()
            .find(|s| s.source.port == client_port)
    };

    for found in [find(Some(&[pid])), find(None)] {
        let socket = found.expect("client socket found");
        assert_eq!(socket.pid, pid);
        assert_eq!(socket.source.host, "127.0.0.1");
        assert_eq!(socket.destination.host, "127.0.0.1");
        assert_eq!(socket.destination.port, proxy_port);
    }
    // The accepted side points back at the client port, not the proxy port, so it is
    // never mistaken for a client socket.
    let all = LibprocSocketSource
        .sockets(proxy_port, Some(&[pid]))
        .unwrap();
    assert_eq!(all.len(), 1);

    // A closed client socket is no longer reported.
    drop(client);
    assert!(find(Some(&[pid])).is_none());
}
