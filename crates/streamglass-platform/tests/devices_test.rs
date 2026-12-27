use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use streamglass_platform::cert::{parse_public_certificate, sha256_hex_upper};
use streamglass_platform::device_inventory::{MetroFuture, MetroProber};
use streamglass_platform::device_setup::LanInfo;
use streamglass_platform::devices::{
    AdbEnv, DeviceActionInput, DeviceService, DeviceServiceConfig, SavedProxyEndpoint,
    find_adb_with_env, get_lan_info,
};
use streamglass_platform::runner::testing::MockCommandRunner;
use streamglass_platform::runner::{CommandOutput, PlatformError};
use uuid::Uuid;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn make_synthetic_pem(cn: &str) -> String {
    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.push(content.len() as u8);
        out.extend_from_slice(content);
        out
    }
    let mut atv = der_tlv(0x06, &[0x55, 0x04, 0x03]);
    atv.extend_from_slice(&der_tlv(0x0c, cn.as_bytes()));
    let subject = der_tlv(0x30, &der_tlv(0x31, &der_tlv(0x30, &atv)));
    let cert_der = der_tlv(0x30, &subject);
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        BASE64.encode(&cert_der)
    )
}

#[derive(Clone)]
struct SimSpec {
    udid: String,
    name: String,
    state: String,
}

struct MockMetro(bool);
impl MetroProber for MockMetro {
    fn probe(&self) -> MetroFuture<'_> {
        let v = self.0;
        Box::pin(async move { v })
    }
}

type SecurityFn = Arc<dyn Fn(&[String]) -> Result<CommandOutput, PlatformError> + Send + Sync>;

struct DevicesFixtureOpts {
    route4: Option<String>,
    route6: Option<String>,
    fail_elevation: bool,
    authenticated: bool,
    captured: bool,
    simulators: Option<Vec<SimSpec>>,
    direct_network: bool,
    fail_simulator: bool,
    generic_denial: bool,
    groups: Option<String>,
    no_op_writes: bool,
    security_fn: Option<SecurityFn>,
    ensure_starts: Arc<AtomicUsize>,
    listening: Arc<AtomicBool>,
}

impl Default for DevicesFixtureOpts {
    fn default() -> Self {
        Self {
            route4: Some("en0".into()),
            route6: Some("en0".into()),
            fail_elevation: false,
            authenticated: false,
            captured: false,
            simulators: None,
            direct_network: false,
            fail_simulator: false,
            generic_denial: false,
            groups: Some("staff admin".into()),
            no_op_writes: false,
            security_fn: None,
            ensure_starts: Arc::new(AtomicUsize::new(0)),
            listening: Arc::new(AtomicBool::new(true)),
        }
    }
}

struct DevicesFixture {
    dir: TempDir,
    runner: MockCommandRunner,
    proxies: Arc<Mutex<HashMap<String, SavedProxyEndpoint>>>,
    route4: Arc<Mutex<Option<String>>>,
    route6: Arc<Mutex<Option<String>>>,
    no_op_writes: Arc<AtomicBool>,
    service: DeviceService,
    restart_fn: Arc<dyn Fn() -> DeviceService + Send + Sync>,
    /// Whether this account may change network settings without a password right now.
    permitted: Arc<AtomicBool>,
}

fn parse_single_quoted_tokens(cmd: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let bytes = cmd.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            i += 1;
            let start = i;
            while i < bytes.len() && bytes[i] != b'\'' {
                i += 1;
            }
            tokens.push(String::from_utf8_lossy(&bytes[start..i]).into_owned());
        }
        i += 1;
    }
    tokens
}

impl DevicesFixture {
    fn new(opts: DevicesFixtureOpts) -> Self {
        let dir = TempDir::new("sg-devices");
        let cert_path = dir.path.join("ca.pem");
        let proxies: Arc<Mutex<HashMap<String, SavedProxyEndpoint>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let route4 = Arc::new(Mutex::new(opts.route4));
        let route6 = Arc::new(Mutex::new(opts.route6));
        let no_op_writes = Arc::new(AtomicBool::new(opts.no_op_writes));
        let permitted = Arc::new(AtomicBool::new(opts.direct_network));
        let captured = opts.captured;

        let proxy_state = {
            let proxies = Arc::clone(&proxies);
            move |target: &str, ptype: &str| -> SavedProxyEndpoint {
                let key = format!("{target}:{ptype}");
                let mut map = proxies.lock();
                map.entry(key)
                    .or_insert_with(|| SavedProxyEndpoint {
                        enabled: captured || ptype == "web",
                        host: if captured {
                            "127.0.0.1".into()
                        } else {
                            "previous.example".into()
                        },
                        port: if captured {
                            "8080".into()
                        } else {
                            "3128".into()
                        },
                    })
                    .clone()
            }
        };

        let apply_network_change = {
            let proxies = Arc::clone(&proxies);
            let no_op = Arc::clone(&no_op_writes);
            move |args: &[String]| {
                if no_op.load(Ordering::SeqCst) {
                    return;
                }
                let ptype = if args[0].contains("secureweb") {
                    "secureweb"
                } else {
                    "web"
                };
                let key = format!("{}:{ptype}", args[1]);
                let mut map = proxies.lock();
                let entry = map.entry(key).or_insert_with(|| SavedProxyEndpoint {
                    enabled: captured || ptype == "web",
                    host: if captured {
                        "127.0.0.1".into()
                    } else {
                        "previous.example".into()
                    },
                    port: if captured {
                        "8080".into()
                    } else {
                        "3128".into()
                    },
                });
                if args[0].ends_with("proxystate") {
                    entry.enabled = args[2] == "on";
                } else {
                    entry.host = args[2].clone();
                    entry.port = args[3].clone();
                }
            }
        };

        let runner = {
            let groups = opts.groups.clone();
            let sec_fn = opts.security_fn.clone();
            let simulators = opts.simulators.clone();
            let fail_sim = opts.fail_simulator;
            let permitted = Arc::clone(&permitted);
            let generic_denial = opts.generic_denial;
            let authenticated = opts.authenticated;
            let fail_elev = opts.fail_elevation;
            let r4 = Arc::clone(&route4);
            let r6 = Arc::clone(&route6);
            let ps = proxy_state.clone();
            let apply = apply_network_change.clone();

            MockCommandRunner::from_sync(move |file, args, _env| {
                if file.ends_with("/id") {
                    return match &groups {
                        None => Err(PlatformError::Command("Cannot read groups".into())),
                        Some(g) => Ok(CommandOutput::ok(g.clone())),
                    };
                }
                if file.ends_with("/security") {
                    if let Some(ref f) = sec_fn {
                        return f(args);
                    }
                    return Ok(CommandOutput::ok(""));
                }
                if file.ends_with("/xcrun") && fail_sim && args.iter().any(|a| a == "add-root-cert")
                {
                    return Err(PlatformError::Command("Simulator trust denied".into()));
                }
                if file.ends_with("/xcrun")
                    && let Some(ref sims) = simulators
                {
                    if args.iter().any(|a| a == "list") {
                        let arr: Vec<Value> = sims
                            .iter()
                            .map(|s| json!({ "udid": s.udid, "name": s.name, "state": s.state }))
                            .collect();
                        return Ok(CommandOutput::ok(
                            json!({ "devices": { "iOS": arr } }).to_string(),
                        ));
                    }
                    return Ok(CommandOutput::ok(""));
                }
                if file.ends_with("/networksetup") {
                    if args[0] == "-listallnetworkservices" {
                        return Ok(CommandOutput::ok(
                            "An asterisk denotes disabled services.\nAX88179B USB\nWi-Fi\nVPN\n*Disabled\n",
                        ));
                    }
                    if args[0] == "-listnetworkserviceorder" {
                        return Ok(CommandOutput::ok(
                            "(1) AX88179B USB\n(Hardware Port: USB, Device: en9)\n(2) Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)\n(3) VPN\n(Hardware Port: VPN, Device: utun7)",
                        ));
                    }
                    if args[0].starts_with("-set") {
                        if !permitted.load(Ordering::SeqCst) {
                            return Err(PlatformError::Command(if generic_denial {
                                format!("Command failed: /usr/sbin/networksetup {}", args.join(" "))
                            } else {
                                "Requires root privileges".into()
                            }));
                        }
                        apply(args);
                        return Ok(CommandOutput::ok(""));
                    }
                    if args[0].starts_with("-get") {
                        let ptype = if args[0].contains("secureweb") {
                            "secureweb"
                        } else {
                            "web"
                        };
                        let p = ps(&args[1], ptype);
                        return Ok(CommandOutput::ok(format!(
                            "Enabled: {}\nServer: {}\nPort: {}\nAuthenticated Proxy Enabled: {}",
                            if p.enabled { "Yes" } else { "No" },
                            p.host,
                            p.port,
                            if authenticated { "1" } else { "0" }
                        )));
                    }
                }
                if file.ends_with("/route") {
                    let dev = if args.iter().any(|a| a == "-inet6") {
                        r6.lock().clone()
                    } else {
                        r4.lock().clone()
                    };
                    return match dev {
                        None => Err(PlatformError::Command("No route".into())),
                        Some(d) => Ok(CommandOutput::ok(format!(
                            "route to: default\n interface: {d}\n"
                        ))),
                    };
                }
                if file.ends_with("/osascript") {
                    if fail_elev {
                        return Err(PlatformError::Command("User cancelled".into()));
                    }
                    for cmd in args[1].split(" && ") {
                        let tokens = parse_single_quoted_tokens(cmd);
                        if tokens.first().is_some_and(|t| t.ends_with("/networksetup")) {
                            apply(&tokens[1..]);
                        }
                    }
                    return Ok(CommandOutput::ok(""));
                }
                Err(PlatformError::Command("Tool not installed".into()))
            })
        };

        let ensure_starts = Arc::clone(&opts.ensure_starts);
        let listening = Arc::clone(&opts.listening);
        let data_dir = dir.path.clone();
        let runner_cl = runner.clone();
        let restart_fn: Arc<dyn Fn() -> DeviceService + Send + Sync> = Arc::new(move || {
            let es = Arc::clone(&ensure_starts);
            let listening = Arc::clone(&listening);
            let mut cfg = DeviceServiceConfig::with_defaults(
                data_dir.clone(),
                cert_path.clone(),
                8080,
                Arc::new(runner_cl.clone()),
            );
            cfg.platform = "darwin".into();
            cfg.adb_env = AdbEnv {
                android_home: None,
                android_sdk_root: None,
                home_dir: Some(data_dir.clone()),
            };
            cfg.ensure_proxy_listening = Arc::new(move || {
                es.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            });
            cfg.proxy_listening = Arc::new(move || listening.load(Ordering::SeqCst));
            cfg.get_lan_info = Arc::new(|| {
                Box::pin(async {
                    Ok(LanInfo {
                        enabled: true,
                        address: Some("192.0.2.1".into()),
                        setup_url: None,
                    })
                })
            });
            cfg.metro_prober = Arc::new(MockMetro(false));
            DeviceService::try_new(cfg).unwrap()
        });

        let service = restart_fn();
        Self {
            dir,
            runner,
            proxies,
            route4,
            route6,
            no_op_writes,
            service,
            restart_fn,
            permitted,
        }
    }

    fn asked_for_password(&self) -> bool {
        self.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    }

    fn restart(&self) -> DeviceService {
        (self.restart_fn)()
    }

    fn proxy_state(&self, target: &str, ptype: &str) -> SavedProxyEndpoint {
        self.proxies
            .lock()
            .get(&format!("{target}:{ptype}"))
            .cloned()
            .unwrap()
    }

    fn read_state_file(&self) -> Value {
        let raw = std::fs::read_to_string(self.dir.path.join("device-proxy-state.json")).unwrap();
        serde_json::from_str(&raw).unwrap()
    }
}

#[tokio::test]
async fn mac_certificate_status_matches_active_ca_and_distinguishes_trust_rejection() {
    let current_ca = make_synthetic_pem("Streamglass Current CA");
    let other_ca = make_synthetic_pem("Other CA");
    let hash_line = |pem: &str| {
        let cert = parse_public_certificate(pem).unwrap();
        format!("SHA-256 hash: {}", sha256_hex_upper(&cert.der))
    };

    let installed_in_sys = Arc::new(AtomicBool::new(false));
    let trust_error: Arc<Mutex<Option<PlatformError>>> = Arc::new(Mutex::new(None));

    let f = DevicesFixture::new(DevicesFixtureOpts {
        security_fn: Some({
            let installed_in_sys = Arc::clone(&installed_in_sys);
            let trust_error = Arc::clone(&trust_error);
            let cur = current_ca.clone();
            let oth = other_ca.clone();
            Arc::new(move |args| {
                if args[0] == "find-certificate" {
                    let match_cur = installed_in_sys.load(Ordering::SeqCst)
                        && args
                            .iter()
                            .any(|a| a == "/Library/Keychains/System.keychain");
                    return Ok(CommandOutput::ok(hash_line(if match_cur {
                        &cur
                    } else {
                        &oth
                    })));
                }
                if let Some(ref err) = *trust_error.lock() {
                    return Err(match err {
                        PlatformError::CommandFailed {
                            program,
                            status_code,
                            stdout,
                            stderr,
                        } => PlatformError::CommandFailed {
                            program: program.clone(),
                            status_code: *status_code,
                            stdout: stdout.clone(),
                            stderr: stderr.clone(),
                        },
                        other => PlatformError::Command(other.to_string()),
                    });
                }
                Ok(CommandOutput::ok(""))
            })
        }),
        ..Default::default()
    });

    std::fs::write(f.dir.path.join("ca.pem"), &current_ca).unwrap();
    let st1 = f.service.list().await.unwrap().mac_certificate.unwrap();
    assert!(!st1.installed);
    assert_eq!(st1.trusted, None);
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"verify-cert".into()))
    );

    installed_in_sys.store(true, Ordering::SeqCst);
    let st2 = f.service.list().await.unwrap().mac_certificate.unwrap();
    assert!(st2.installed);
    assert_eq!(st2.trusted, Some(true));
    assert!(f.runner.commands().iter().any(|c| {
        c.program == "/usr/bin/security"
            && c.args
                == vec![
                    "verify-cert",
                    "-c",
                    &f.dir.path.join("ca.pem").to_string_lossy(),
                    "-p",
                    "ssl",
                    "-l",
                    "-L",
                ]
    }));

    *trust_error.lock() = Some(PlatformError::CommandFailed {
        program: "/usr/bin/security".into(),
        status_code: Some(1),
        stdout: String::new(),
        stderr: "Cert Verify Result: certificate is not trusted".into(),
    });
    let st3 = f.service.list().await.unwrap().mac_certificate.unwrap();
    assert!(st3.installed);
    assert_eq!(st3.trusted, Some(false));

    *trust_error.lock() = Some(PlatformError::Command("Keychain probe timed out".into()));
    let st4 = f.service.list().await.unwrap().mac_certificate.unwrap();
    assert!(st4.installed);
    assert_eq!(st4.trusted, None);
}

#[tokio::test]
async fn mac_setup_selects_active_interface_rather_than_first_service() {
    let f = DevicesFixture::new(DevicesFixtureOpts::default());
    let devices = f.service.list().await.unwrap();
    assert_eq!(devices.active_network_id.as_deref(), Some("Wi-Fi"));
    assert_eq!(
        devices
            .network_services
            .iter()
            .find(|s| s.id == "Wi-Fi")
            .unwrap()
            .interface
            .as_deref(),
        Some("en0")
    );
    assert_eq!(devices.network_services.len(), 3);
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
}

#[tokio::test]
async fn different_ip_routes_and_unknown_vpn_routes_require_explicit_selection() {
    for (r4, r6) in [
        (Some("en0"), Some("en9")),
        (Some("utun99"), None),
        (None, None),
    ] {
        let f = DevicesFixture::new(DevicesFixtureOpts {
            route4: r4.map(str::to_string),
            route6: r6.map(str::to_string),
            ..Default::default()
        });
        let devices = f.service.list().await.unwrap();
        assert!(devices.active_network_id.is_none());
        let err = f
            .service
            .perform(DeviceActionInput {
                action: "mac-enable-proxy".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Select an available"));
        assert!(
            !f.runner
                .commands()
                .iter()
                .any(|c| c.program.ends_with("/osascript"))
        );
    }
}

#[tokio::test]
async fn enabling_changes_only_chosen_service_and_restores_original_proxy_settings() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        route6: None,
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let saved = f.read_state_file();
    assert_eq!(
        saved.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec!["mac:Wi-Fi"]
    );
    assert_eq!(
        saved["mac:Wi-Fi"]["secureweb"],
        json!({ "enabled": false, "host": "previous.example", "port": "3128" })
    );

    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(f.read_state_file(), saved);
    assert!(!f.asked_for_password());

    // macOS starts requiring a password; Disable capture is a click, so it may ask for one.
    f.permitted.store(false, Ordering::SeqCst);
    f.service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let elevated: Vec<String> = f
        .runner
        .commands()
        .into_iter()
        .filter(|c| c.program.ends_with("/osascript"))
        .map(|c| c.args[1].clone())
        .collect();
    assert_eq!(elevated.len(), 1);
    assert!(
        elevated
            .iter()
            .all(|c| c.contains("Wi-Fi") && !c.contains("AX88179B USB") && !c.contains("VPN"))
    );
    assert!(elevated[0].contains("previous.example"));
    assert!(elevated[0].contains("-setsecurewebproxystate") && elevated[0].contains("off"));
    assert_eq!(f.read_state_file(), json!({}));
}

#[tokio::test]
async fn cancelled_administrator_request_keeps_restoration_snapshot() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        fail_elevation: true,
        direct_network: true,
        ..Default::default()
    });
    let action = |action: &str| DeviceActionInput {
        action: action.into(),
        ..Default::default()
    };
    f.service.perform(action("mac-enable-proxy")).await.unwrap();
    f.permitted.store(false, Ordering::SeqCst);
    let err = f
        .service
        .perform(action("mac-restore-proxy"))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("User cancelled"));
    let devices = f.service.list().await.unwrap();
    assert!(
        devices
            .network_services
            .iter()
            .find(|s| s.id == "Wi-Fi")
            .unwrap()
            .can_restore
    );
    assert!(!devices.monitor_enabled);
    assert!(f.read_state_file()["mac:Wi-Fi"].is_object());
}

#[tokio::test]
async fn authenticated_existing_proxies_are_never_overwritten() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        authenticated: true,
        ..Default::default()
    });
    let err = f
        .service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Authenticated proxies"));
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
}

#[tokio::test]
async fn capture_status_requires_both_system_proxy_types_to_use_streamglass_port() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        captured: true,
        ..Default::default()
    });
    let devices = f.service.list().await.unwrap();
    let wifi = devices
        .network_services
        .iter()
        .find(|s| s.id == "Wi-Fi")
        .unwrap();
    assert!(wifi.proxy_enabled);
    assert!(!wifi.can_restore);
}

#[tokio::test]
async fn manual_network_selection_works_when_default_routes_disagree() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        route6: Some("en9".into()),
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            target: Some("AX88179B USB".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(f.proxy_state("AX88179B USB", "web").host, "127.0.0.1");
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");
}

#[tokio::test]
async fn simulator_setup_distinguishes_missing_tools_stopped_and_booted_devices() {
    let unavailable = DevicesFixture::new(DevicesFixtureOpts::default());
    assert!(
        unavailable
            .service
            .list()
            .await
            .unwrap()
            .simulator_notice
            .contains("tools are unavailable")
    );

    let stopped = DevicesFixture::new(DevicesFixtureOpts {
        simulators: Some(vec![SimSpec {
            udid: "sim-stopped".into(),
            name: "Stopped phone".into(),
            state: "Shutdown".into(),
        }]),
        ..Default::default()
    });
    assert!(
        stopped
            .service
            .list()
            .await
            .unwrap()
            .simulator_notice
            .contains("No booted simulator")
    );
    std::fs::write(
        stopped.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----",
    )
    .unwrap();
    let err = stopped
        .service
        .perform(DeviceActionInput {
            action: "simulator-install-ca".into(),
            target: Some("sim-stopped".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Boot the selected simulator"));
    assert!(
        !stopped
            .runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"add-root-cert".into()))
    );

    let booted = DevicesFixture::new(DevicesFixtureOpts {
        simulators: Some(vec![SimSpec {
            udid: "sim-booted".into(),
            name: "Booted phone".into(),
            state: "Booted".into(),
        }]),
        ..Default::default()
    });
    std::fs::write(
        booted.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture\n-----END CERTIFICATE-----",
    )
    .unwrap();
    let res = booted
        .service
        .perform(DeviceActionInput {
            action: "simulator-install-ca".into(),
            target: Some("sim-booted".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        res.message
            .contains("Enable Mac capture on the active network")
    );
    assert!(booted.runner.commands().iter().any(|c| {
        c.args.contains(&"keychain".into())
            && c.args.contains(&"sim-booted".into())
            && c.args.contains(&"add-root-cert".into())
    }));
    assert!(
        !booted
            .runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
}

#[tokio::test]
async fn single_simulator_action_trusts_user_and_sim_certs_and_persists_monitoring() {
    let starts = Arc::new(AtomicUsize::new(0));
    let f = DevicesFixture::new(DevicesFixtureOpts {
        simulators: Some(vec![SimSpec {
            udid: "sim".into(),
            name: "Phone".into(),
            state: "Booted".into(),
        }]),
        direct_network: true,
        ensure_starts: Arc::clone(&starts),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture",
    )
    .unwrap();
    let res = f
        .service
        .perform(DeviceActionInput {
            action: "simulator-prepare".into(),
            target: Some("sim".into()),
            network_target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(res.message.contains("Simulator capture prepared"));
    assert!(starts.load(Ordering::SeqCst) > 0);
    let trust = f
        .runner
        .commands()
        .into_iter()
        .find(|c| c.args.contains(&"add-trusted-cert".into()))
        .unwrap();
    assert!(trust.args.iter().any(|v| v.ends_with("login.keychain-db")));
    assert!(!trust.args.contains(&"-d".into()));
    assert!(
        f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"add-root-cert".into()) && c.args.contains(&"sim".into()))
    );
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
    let intent: Value = serde_json::from_str(
        &std::fs::read_to_string(f.dir.path.join("mac-monitor.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(intent, json!({ "enabled": true, "override": "Wi-Fi" }));

    f.service.restore_monitor(true).await.unwrap();
    assert_eq!(
        f.service.list().await.unwrap().monitor_target.as_deref(),
        Some("Wi-Fi")
    );
    f.service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(f.service.list().await.unwrap().monitor_target.is_none());
    let before = f.runner.commands().len();
    f.service.restore_monitor(true).await.unwrap();
    assert_eq!(f.runner.commands().len(), before);
}

#[tokio::test]
async fn startup_restores_listener_without_prompting_when_proxy_already_matches() {
    let starts = Arc::new(AtomicUsize::new(0));
    let f = DevicesFixture::new(DevicesFixtureOpts {
        captured: true,
        ensure_starts: Arc::clone(&starts),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("mac-monitor.json"),
        json!({ "target": "Wi-Fi" }).to_string(),
    )
    .unwrap();
    f.service.restore_monitor(true).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert!(!f.runner.commands().iter().any(|c| {
        c.program.ends_with("/osascript") || c.args.first().is_some_and(|a| a.starts_with("-set"))
    }));
}

#[tokio::test]
async fn startup_reports_administrator_requirement_without_authentication_dialog() {
    let f = DevicesFixture::new(DevicesFixtureOpts::default());
    std::fs::write(
        f.dir.path.join("mac-monitor.json"),
        json!({ "target": "Wi-Fi" }).to_string(),
    )
    .unwrap();
    let err = f.service.restore_monitor(true).await.unwrap_err();
    assert!(err.to_string().contains("without a password"));
    // The UI shows manual proxy steps for this instead of the error text.
    assert!(f.service.list().await.unwrap().monitor_needs_manual_proxy);
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
    assert_eq!(
        f.service.list().await.unwrap().monitor_target.as_deref(),
        Some("Wi-Fi")
    );
}

#[tokio::test]
async fn simulator_preparation_rejects_stopped_devices_before_any_changes() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        simulators: Some(vec![SimSpec {
            udid: "sim".into(),
            name: "Phone".into(),
            state: "Shutdown".into(),
        }]),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture",
    )
    .unwrap();
    let err = f
        .service
        .perform(DeviceActionInput {
            action: "simulator-prepare".into(),
            target: Some("sim".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Boot the selected"));
    assert!(!f.runner.commands().iter().any(|c| {
        c.args.contains(&"add-trusted-cert".into())
            || c.args.contains(&"add-root-cert".into())
            || c.args.first().is_some_and(|a| a.starts_with("-set"))
    }));
}

#[tokio::test]
async fn monitor_intent_survives_restart_while_restoration_settings_stay_intact() {
    let starts = Arc::new(AtomicUsize::new(0));
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ensure_starts: Arc::clone(&starts),
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let original = std::fs::read_to_string(f.dir.path.join("device-proxy-state.json")).unwrap();
    f.restart().restore_monitor(true).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
    assert_eq!(
        std::fs::read_to_string(f.dir.path.join("device-proxy-state.json")).unwrap(),
        original
    );
    f.restart()
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    f.restart().restore_monitor(true).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn legacy_snapshots_migrate_only_when_system_still_points_to_streamglass() {
    for captured in [true, false] {
        let starts = Arc::new(AtomicUsize::new(0));
        let f = DevicesFixture::new(DevicesFixtureOpts {
            captured,
            ensure_starts: Arc::clone(&starts),
            ..Default::default()
        });
        std::fs::write(
            f.dir.path.join("device-proxy-state.json"),
            json!({ "mac:Wi-Fi": { "web": {}, "secureweb": {} } }).to_string(),
        )
        .unwrap();
        f.service.restore_monitor(true).await.unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), if captured { 1 } else { 0 });
        assert_eq!(
            f.service.list().await.unwrap().monitor_target.as_deref(),
            if captured { Some("Wi-Fi") } else { None }
        );
    }
}

#[tokio::test]
async fn simulator_setup_reports_completed_steps_when_simulator_cert_fails() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        fail_simulator: true,
        simulators: Some(vec![SimSpec {
            udid: "sim".into(),
            name: "Phone".into(),
            state: "Booted".into(),
        }]),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture",
    )
    .unwrap();
    let err = f
        .service
        .perform(DeviceActionInput {
            action: "simulator-prepare".into(),
            target: Some("sim".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("Proxy listener started; Mac user certificate trusted"));
    assert!(msg.contains("Setup did not finish: command execution failed: Simulator trust denied"));
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.args.first().is_some_and(|a| a.starts_with("-set")))
    );
    assert!(f.service.list().await.unwrap().monitor_target.is_none());
}

#[tokio::test]
async fn failed_combined_proxy_preparation_keeps_original_snapshot_without_monitor_ownership() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        fail_elevation: true,
        simulators: Some(vec![SimSpec {
            udid: "sim".into(),
            name: "Phone".into(),
            state: "Booted".into(),
        }]),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture",
    )
    .unwrap();
    let res = f
        .service
        .perform(DeviceActionInput {
            action: "simulator-prepare".into(),
            target: Some("sim".into()),
            network_target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(res.partial, Some(true));
    assert!(
        res.message
            .contains("simulator certificate installed. Set the Mac proxy to 127.0.0.1:")
    );
    assert!(!res.message.contains("administrator approval"));
    let original = f.read_state_file();
    assert_eq!(
        original["mac:Wi-Fi"]["secureweb"],
        json!({ "enabled": false, "host": "previous.example", "port": "3128" })
    );
    assert!(!f.service.list().await.unwrap().monitor_enabled);
    let before = f
        .runner
        .commands()
        .iter()
        .filter(|c| c.args.first().is_some_and(|a| a.starts_with("-set")))
        .count();
    f.service.restore_monitor(true).await.unwrap();
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.args.first().is_some_and(|a| a.starts_with("-set")))
            .count(),
        before
    );
    assert_eq!(f.read_state_file(), original);
}

#[tokio::test]
async fn enabling_capture_never_asks_for_a_password() {
    for groups in [Some("staff everyone"), Some("staff admin"), None] {
        for generic_denial in [false, true] {
            let f = DevicesFixture::new(DevicesFixtureOpts {
                groups: groups.map(String::from),
                generic_denial,
                ..Default::default()
            });
            let err = f
                .service
                .perform(DeviceActionInput {
                    action: "mac-enable-proxy".into(),
                    target: Some("Wi-Fi".into()),
                    ..Default::default()
                })
                .await
                .unwrap_err();
            // The UI answers this with the manual proxy steps.
            assert!(err.is_proxy_permission(), "{err}");
            assert!(err.to_string().contains("Ask IT"));
            assert!(!f.service.list().await.unwrap().monitor_enabled);
            assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");

            // Nothing was changed, so quitting has nothing to restore or report.
            let q = f.service.prepare_quit().await.unwrap();
            assert!(q.errors.is_empty() && q.remaining_proxy_targets.is_empty());
            assert_eq!(f.read_state_file(), json!({}));
            assert!(!f.asked_for_password());
        }
    }
}

#[tokio::test]
async fn standard_account_can_install_user_and_simulator_certs_without_changing_proxies() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        groups: Some("staff".into()),
        simulators: Some(vec![SimSpec {
            udid: "sim".into(),
            name: "Phone".into(),
            state: "Booted".into(),
        }]),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture",
    )
    .unwrap();
    let res = f
        .service
        .perform(DeviceActionInput {
            action: "simulator-certificates".into(),
            target: Some("sim".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(res.message.contains("System proxy settings are unchanged"));
    assert!(
        f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"add-trusted-cert".into()))
    );
    assert!(
        f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"add-root-cert".into()))
    );
    assert!(!f.runner.commands().iter().any(|c| {
        c.program.ends_with("/osascript") || c.args.first().is_some_and(|a| a.starts_with("-set"))
    }));
}

#[tokio::test]
async fn standard_account_combined_setup_completes_certs_and_reports_skipped_proxy() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        groups: Some("staff".into()),
        simulators: Some(vec![SimSpec {
            udid: "sim".into(),
            name: "Phone".into(),
            state: "Booted".into(),
        }]),
        ..Default::default()
    });
    std::fs::write(
        f.dir.path.join("ca.pem"),
        "-----BEGIN CERTIFICATE-----\nfixture",
    )
    .unwrap();
    let res = f
        .service
        .perform(DeviceActionInput {
            action: "simulator-prepare".into(),
            target: Some("sim".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(res.partial, Some(true));
    assert!(res.message.contains(
        "Mac user certificate trusted; simulator certificate installed. Set the Mac proxy to 127.0.0.1:8080 manually"
    ));
    assert!(res.message.contains("127.0.0.1:8080"));
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
}

#[tokio::test]
async fn disabling_asks_only_administrators_for_a_password() {
    for (groups, generic_denial) in [
        ("staff admin", true),
        ("staff admin", false),
        ("staff", true),
    ] {
        let f = DevicesFixture::new(DevicesFixtureOpts {
            groups: Some(groups.into()),
            direct_network: true,
            generic_denial,
            ..Default::default()
        });
        let action = |action: &str| DeviceActionInput {
            action: action.into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        };
        f.service.perform(action("mac-enable-proxy")).await.unwrap();
        f.permitted.store(false, Ordering::SeqCst);
        let result = f.service.perform(action("mac-restore-proxy")).await;
        if groups.contains("admin") {
            result.unwrap();
            assert!(f.asked_for_password());
            assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");
        } else {
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("This account cannot change system proxy settings"),
                "{err}"
            );
            assert!(!f.asked_for_password());
        }
    }
}

#[tokio::test]
async fn successful_exit_from_noop_network_command_cannot_claim_monitor_ownership() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        no_op_writes: true,
        ..Default::default()
    });
    let err = f
        .service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("did not match the requested configuration")
    );
    assert!(!f.service.list().await.unwrap().monitor_enabled);
    assert_eq!(
        f.read_state_file()["mac:Wi-Fi"]["web"],
        json!({ "enabled": true, "host": "previous.example", "port": "3128" })
    );
}

#[tokio::test]
async fn noop_restore_disables_monitoring_and_retains_original_settings_for_recovery() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let original = std::fs::read_to_string(f.dir.path.join("device-proxy-state.json")).unwrap();
    f.no_op_writes.store(true, Ordering::SeqCst);
    let err = f
        .service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("did not match the requested configuration")
    );
    assert!(!f.service.list().await.unwrap().monitor_enabled);
    assert_eq!(
        std::fs::read_to_string(f.dir.path.join("device-proxy-state.json")).unwrap(),
        original
    );
    f.no_op_writes.store(false, Ordering::SeqCst);
    f.service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(f.service.list().await.unwrap().monitor_target.is_none());
}

#[tokio::test]
async fn automatic_monitor_follows_wifi_to_ethernet_without_device_inventory_or_restart() {
    let starts = Arc::new(AtomicUsize::new(0));
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ensure_starts: Arc::clone(&starts),
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let before = f.runner.commands().len();
    *f.route4.lock() = Some("en9".into());
    *f.route6.lock() = Some("en9".into());
    f.service.reconcile_monitor(false).await.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    assert_eq!(f.proxy_state("AX88179B USB", "web").host, "127.0.0.1");
    assert!(!f.runner.commands()[before..].iter().any(|c| {
        c.program.ends_with("/xcrun")
            || c.args.contains(&"devices".into())
            || c.args.contains(&"-listallnetworkservices".into())
    }));
    let mut keys: Vec<String> = f
        .read_state_file()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["mac:AX88179B USB", "mac:Wi-Fi"]);

    f.service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        f.proxy_state("AX88179B USB", "web").host,
        "previous.example"
    );
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");
    let after = f.runner.commands().len();
    f.service.reconcile_monitor(false).await.unwrap();
    assert_eq!(f.runner.commands().len(), after);
}

#[tokio::test]
async fn background_permission_failure_keeps_automatic_intent_without_admin_dialog() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    f.permitted.store(false, Ordering::SeqCst);
    let before = f.runner.commands().len();
    *f.route4.lock() = Some("en9".into());
    *f.route6.lock() = Some("en9".into());
    let err = f.service.reconcile_monitor(false).await.unwrap_err();
    assert!(err.to_string().contains("without a password"));
    assert!(
        !f.runner.commands()[before..]
            .iter()
            .any(|c| c.program.ends_with("/osascript"))
    );
    let intent: Value = serde_json::from_str(
        &std::fs::read_to_string(f.dir.path.join("mac-monitor.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(intent["enabled"], true);
    assert!(f.read_state_file()["mac:AX88179B USB"].is_object());
}

#[tokio::test]
async fn disable_retries_every_saved_network_after_failed_restore() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    *f.route4.lock() = Some("en9".into());
    *f.route6.lock() = Some("en9".into());
    f.service.reconcile_monitor(false).await.unwrap();
    f.no_op_writes.store(true, Ordering::SeqCst);
    let err = f
        .service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("Some saved proxies still need restoration")
    );
    let intent: Value = serde_json::from_str(
        &std::fs::read_to_string(f.dir.path.join("mac-monitor.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(intent["enabled"], false);
    assert_eq!(f.read_state_file().as_object().unwrap().len(), 2);

    f.no_op_writes.store(false, Ordering::SeqCst);
    f.service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(f.read_state_file(), json!({}));
}

#[tokio::test]
async fn quit_restores_every_monitored_mac_network_and_keeps_next_launch_preference() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    *f.route4.lock() = Some("en9".into());
    *f.route6.lock() = Some("en9".into());
    f.service.reconcile_monitor(false).await.unwrap();
    let before = f.runner.commands().len();
    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    for target in ["Wi-Fi", "AX88179B USB"] {
        assert_eq!(
            f.proxy_state(target, "web"),
            SavedProxyEndpoint {
                enabled: true,
                host: "previous.example".into(),
                port: "3128".into()
            }
        );
        assert_eq!(
            f.proxy_state(target, "secureweb"),
            SavedProxyEndpoint {
                enabled: false,
                host: "previous.example".into(),
                port: "3128".into()
            }
        );
    }
    assert!(!f.runner.commands()[before..].iter().any(|c| {
        c.program.ends_with("/osascript")
            || c.program.ends_with("/xcrun")
            || c.args.contains(&"devices".into())
    }));
    let intent: Value = serde_json::from_str(
        &std::fs::read_to_string(f.dir.path.join("mac-monitor.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(intent["enabled"], true);
    assert_eq!(f.read_state_file(), json!({}));

    let after = f.runner.commands().len();
    *f.route4.lock() = Some("en0".into());
    *f.route6.lock() = Some("en0".into());
    f.service.reconcile_monitor(false).await.unwrap();
    assert_eq!(f.runner.commands().len(), after);

    let next = f.restart();
    next.restore_monitor(true).await.unwrap();
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "127.0.0.1");
    assert!(next.prepare_quit().await.unwrap().errors.is_empty());
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");
}

#[tokio::test]
async fn quit_drops_stale_simulator_ownership_entry_once_mac_proxy_restored() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let file = f.dir.path.join("device-proxy-state.json");
    let mut state: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    state["ios-simulator:ABC-123"] = json!({ "macOwned": true });
    std::fs::write(&file, state.to_string()).unwrap();

    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    assert_eq!(f.read_state_file(), json!({}));
}

#[tokio::test]
async fn quit_preserves_externally_changed_proxy_fields_while_restoring_owned_fields() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    f.proxies.lock().insert(
        "Wi-Fi:web".into(),
        SavedProxyEndpoint {
            enabled: true,
            host: "it.example".into(),
            port: "9000".into(),
        },
    );
    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    assert_eq!(
        f.proxy_state("Wi-Fi", "web"),
        SavedProxyEndpoint {
            enabled: true,
            host: "it.example".into(),
            port: "9000".into()
        }
    );
    assert_eq!(
        f.proxy_state("Wi-Fi", "secureweb"),
        SavedProxyEndpoint {
            enabled: false,
            host: "previous.example".into(),
            port: "3128".into()
        }
    );
}

#[tokio::test]
async fn quit_retains_failed_snapshots_and_never_requests_admin_credentials() {
    // Either the change silently has no effect, or the account lost its rights since enabling.
    for still_permitted in [true, false] {
        let f = DevicesFixture::new(DevicesFixtureOpts {
            direct_network: true,
            ..Default::default()
        });
        f.service
            .perform(DeviceActionInput {
                action: "mac-enable-proxy".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        let original = std::fs::read_to_string(f.dir.path.join("device-proxy-state.json")).unwrap();
        if still_permitted {
            f.no_op_writes.store(true, Ordering::SeqCst);
        } else {
            f.permitted.store(false, Ordering::SeqCst);
        }
        let before = f.runner.commands().len();
        let res = f.service.prepare_quit().await.unwrap();
        assert_eq!(res.remaining_proxy_targets, vec!["mac:Wi-Fi"]);
        assert_eq!(res.errors.len(), 1);
        assert!(
            !f.runner.commands()[before..]
                .iter()
                .any(|c| c.program.ends_with("/osascript"))
        );
        assert_eq!(
            std::fs::read_to_string(f.dir.path.join("device-proxy-state.json")).unwrap(),
            original
        );
        assert!(f.service.monitor_status().await.unwrap().monitor_enabled);
        if still_permitted {
            f.no_op_writes.store(false, Ordering::SeqCst);
            f.service.restore_monitor(false).await.unwrap();
            let q2 = f.service.prepare_quit().await.unwrap();
            assert!(q2.remaining_proxy_targets.is_empty());
            assert!(q2.errors.is_empty());
        }
    }
}

#[tokio::test]
async fn quit_preserves_legacy_android_snapshots_for_explicit_restore_without_warning() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let file = f.dir.path.join("device-proxy-state.json");
    let mut saved: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    saved["android:fixture-phone"] = json!({ "http_proxy": ":0" });
    std::fs::write(&file, saved.to_string()).unwrap();
    let before = f.runner.commands().len();
    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    assert_eq!(
        f.read_state_file(),
        json!({ "android:fixture-phone": { "http_proxy": ":0" } })
    );
    assert!(
        !f.runner.commands()[before..]
            .iter()
            .any(|c| c.program.contains("adb"))
    );
}

#[tokio::test]
async fn quit_with_no_saved_proxies_performs_no_system_or_device_queries() {
    let f = DevicesFixture::new(DevicesFixtureOpts::default());
    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    assert!(f.runner.commands().is_empty());
}

#[tokio::test]
async fn quit_disables_legacy_snapshot_pointing_back_to_stopped_listener() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        captured: true,
        ..Default::default()
    });
    let original = json!({ "enabled": true, "host": "127.0.0.1", "port": "8080" });
    std::fs::write(
        f.dir.path.join("device-proxy-state.json"),
        json!({ "mac:Wi-Fi": { "web": original, "secureweb": original } }).to_string(),
    )
    .unwrap();
    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    assert!(!f.proxy_state("Wi-Fi", "web").enabled);
    assert!(!f.proxy_state("Wi-Fi", "secureweb").enabled);
}

#[tokio::test]
async fn quit_waits_for_already_queued_enable_before_restoring() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    let (enabling, quitting) = tokio::join!(
        f.service.perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        }),
        f.service.prepare_quit(),
    );
    enabling.unwrap();
    let q = quitting.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(q.errors.is_empty());
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");
    let before = f.runner.commands().len();
    f.service.reconcile_monitor(false).await.unwrap();
    assert_eq!(f.runner.commands().len(), before);
}

struct AdbFixture {
    _dir: TempDir,
    adb: String,
    runner: MockCommandRunner,
    service: DeviceService,
}

impl AdbFixture {
    fn new(remove_fails: bool) -> Self {
        let dir = TempDir::new("sg-adb");
        let sdk = dir.path.join("sdk");
        std::fs::create_dir_all(sdk.join("platform-tools")).unwrap();
        let adb_path = sdk.join("platform-tools/adb");
        std::fs::write(&adb_path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&adb_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let adb = adb_path.to_string_lossy().into_owned();
        let adb_cl = adb.clone();
        let runner = MockCommandRunner::from_sync(move |file, args, _env| {
            if file == adb_cl && args.first().map(String::as_str) == Some("devices") {
                return Ok(CommandOutput::ok(
                    "List of devices attached\nemulator-5554\tdevice\nRF8M123ABC\tunauthorized\n",
                ));
            }
            if file == adb_cl && args.contains(&"--remove".into()) && remove_fails {
                return Err(PlatformError::CommandFailed {
                    program: file.into(),
                    status_code: Some(1),
                    stdout: String::new(),
                    stderr: "adb: error: listener 'tcp:9090' not found".into(),
                });
            }
            if file == adb_cl {
                return Ok(CommandOutput::ok("9090"));
            }
            Err(PlatformError::Command("Tool not installed".into()))
        });

        let mut cfg = DeviceServiceConfig::with_defaults(
            dir.path.clone(),
            dir.path.join("ca.pem"),
            9090,
            Arc::new(runner.clone()),
        );
        cfg.platform = "linux".into();
        cfg.adb_env = AdbEnv {
            android_home: Some(sdk.to_string_lossy().into_owned()),
            android_sdk_root: None,
            home_dir: Some(dir.path.clone()),
        };
        let service = DeviceService::try_new(cfg).unwrap();
        Self {
            _dir: dir,
            adb,
            runner,
            service,
        }
    }
}

#[tokio::test]
async fn adb_reverse_tunnels_proxy_port_and_optionally_metro_for_authorized_device_only() {
    let f = AdbFixture::new(false);
    f.service
        .perform(DeviceActionInput {
            action: "android-reverse".into(),
            target: Some("emulator-5554".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let rev_cmds: Vec<Vec<String>> = f
        .runner
        .argvs()
        .into_iter()
        .filter(|c| c.contains(&"reverse".into()))
        .collect();
    assert_eq!(
        rev_cmds,
        vec![vec![
            f.adb.clone(),
            "-s".into(),
            "emulator-5554".into(),
            "reverse".into(),
            "tcp:9090".into(),
            "tcp:9090".into()
        ]]
    );

    f.runner.clear();
    f.service
        .perform(DeviceActionInput {
            action: "android-reverse".into(),
            target: Some("emulator-5554".into()),
            metro: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let tails: Vec<Vec<String>> = f
        .runner
        .argvs()
        .into_iter()
        .filter(|c| c.contains(&"reverse".into()))
        .map(|c| c[3..].to_vec())
        .collect();
    assert_eq!(
        tails,
        vec![
            vec!["reverse", "tcp:9090", "tcp:9090"],
            vec!["reverse", "tcp:8081", "tcp:8081"]
        ]
    );

    f.runner.clear();
    f.service
        .perform(DeviceActionInput {
            action: "android-reverse-remove".into(),
            target: Some("emulator-5554".into()),
            metro: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let rem_tails: Vec<Vec<String>> = f
        .runner
        .argvs()
        .into_iter()
        .filter(|c| c.contains(&"reverse".into()))
        .map(|c| c[3..].to_vec())
        .collect();
    assert_eq!(
        rem_tails,
        vec![
            vec!["reverse", "--remove", "tcp:9090"],
            vec!["reverse", "--remove", "tcp:8081"]
        ]
    );

    f.runner.clear();
    for target in [
        Some("RF8M123ABC"),
        Some("emulator-5554; rm -rf /"),
        Some(""),
        None,
    ] {
        let err = f
            .service
            .perform(DeviceActionInput {
                action: "android-reverse".into(),
                target: target.map(str::to_string),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Select an available device"));
    }
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"reverse".into()))
    );
}

#[tokio::test]
async fn removing_absent_adb_reverse_is_not_an_error() {
    let f = AdbFixture::new(true);
    let res = f
        .service
        .perform(DeviceActionInput {
            action: "android-reverse-remove".into(),
            target: Some("emulator-5554".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(res.message.contains("removed"));
}

#[tokio::test]
async fn find_adb_and_lan_info_helpers() {
    let dir = TempDir::new("sg-find-adb");
    let sdk = dir.path.join("custom-sdk");
    std::fs::create_dir_all(sdk.join("platform-tools")).unwrap();
    let adb = sdk.join("platform-tools/adb");
    std::fs::write(&adb, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adb, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let runner = MockCommandRunner::from_sync(|_, _, _| Err(PlatformError::Command("no".into())));
    let found = find_adb_with_env(
        &runner,
        &AdbEnv {
            android_home: Some(sdk.to_string_lossy().into_owned()),
            android_sdk_root: None,
            home_dir: None,
        },
    )
    .await;
    assert_eq!(found.as_deref(), Some(adb.to_str().unwrap()));

    let addrs = vec!["192.168.1.20".to_string(), "10.0.0.5".to_string()];
    let lan = get_lan_info(&addrs, true, 9091);
    assert!(lan.enabled);
    assert_eq!(lan.address.as_deref(), Some("192.168.1.20"));
    assert_eq!(lan.setup_url.as_deref(), Some("http://192.168.1.20:9091"));
}

#[tokio::test]
async fn macos_rust_os_constant_is_accepted_as_macos_platform() {
    let dir = TempDir::new("sg-devices-macos");
    let cert_path = dir.path.join("ca.pem");
    std::fs::write(&cert_path, make_synthetic_pem("Streamglass")).unwrap();

    let proxies: Arc<Mutex<HashMap<String, SavedProxyEndpoint>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let runner = {
        let proxies = Arc::clone(&proxies);
        MockCommandRunner::from_sync(move |file, args, _env| {
            if file.ends_with("/security") {
                return Ok(CommandOutput::ok(""));
            }
            if file.ends_with("/route") {
                return Ok(CommandOutput::ok("route to: default\n interface: en0\n"));
            }
            if file.ends_with("/networksetup") {
                if args.first().map(String::as_str) == Some("-listallnetworkservices") {
                    return Ok(CommandOutput::ok(
                        "An asterisk denotes disabled services.\nWi-Fi\n",
                    ));
                }
                if args.first().map(String::as_str) == Some("-listnetworkserviceorder") {
                    return Ok(CommandOutput::ok(
                        "(1) Wi-Fi\n(Hardware Port: Wi-Fi, Device: en0)\n",
                    ));
                }
                if args.first().is_some_and(|a| a.starts_with("-get")) {
                    let ptype = if args[0].contains("secureweb") {
                        "secureweb"
                    } else {
                        "web"
                    };
                    let map = proxies.lock();
                    let p = map.get(&format!("{}:{ptype}", args[1])).cloned().unwrap_or(
                        SavedProxyEndpoint {
                            enabled: false,
                            host: "previous.example".into(),
                            port: "3128".into(),
                        },
                    );
                    return Ok(CommandOutput::ok(format!(
                        "Enabled: {}\nServer: {}\nPort: {}\nAuthenticated Proxy Enabled: 0",
                        if p.enabled { "Yes" } else { "No" },
                        p.host,
                        p.port
                    )));
                }
                if args.first().is_some_and(|a| a.starts_with("-set")) {
                    let ptype = if args[0].contains("secureweb") {
                        "secureweb"
                    } else {
                        "web"
                    };
                    let mut map = proxies.lock();
                    let entry =
                        map.entry(format!("{}:{ptype}", args[1]))
                            .or_insert(SavedProxyEndpoint {
                                enabled: false,
                                host: "previous.example".into(),
                                port: "3128".into(),
                            });
                    if args[0].ends_with("proxystate") {
                        entry.enabled = args[2] == "on";
                    } else {
                        entry.host = args[2].clone();
                        entry.port = args[3].clone();
                    }
                    return Ok(CommandOutput::ok(""));
                }
            }
            Err(PlatformError::Command("Tool not installed".into()))
        })
    };

    let mut cfg =
        DeviceServiceConfig::with_defaults(dir.path.clone(), cert_path, 9090, Arc::new(runner));
    cfg.platform = "macos".into();
    cfg.adb_env = AdbEnv {
        android_home: None,
        android_sdk_root: None,
        home_dir: Some(dir.path.clone()),
    };
    cfg.metro_prober = Arc::new(MockMetro(false));
    let service = DeviceService::try_new(cfg).unwrap();

    service.set_proxy_port(9191);
    assert_eq!(service.list().await.unwrap().proxy_port, 9191);
    assert_eq!(
        service.setup.inventory().await.unwrap().lan.proxy_port,
        9191
    );
    service.set_proxy_port(9090);

    let listed = service.list().await.unwrap();
    assert_eq!(listed.active_network_id.as_deref(), Some("Wi-Fi"));
    assert_ne!(listed.network_notice, "macOS required");
    assert!(listed.mac_certificate.is_some());

    let enabled = service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            target: Some("Wi-Fi".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(enabled.devices.unwrap().monitor_enabled);

    let restored = service
        .perform(DeviceActionInput {
            action: "mac-restore-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!restored.devices.unwrap().monitor_enabled);

    service.dispose().await;
}

#[tokio::test]
async fn quit_restores_the_mac_even_when_android_setup_cannot_be_reverted() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "127.0.0.1");
    // A damaged options file makes the Android step fail.
    std::fs::write(f.dir.path.join("device-setup-options.json"), "{").unwrap();
    let q = f.restart().prepare_quit().await.unwrap();
    assert!(q.remaining_proxy_targets.is_empty());
    assert_eq!(q.errors.len(), 1);
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");
}

#[tokio::test]
async fn restoring_skips_a_local_proxy_that_is_gone_but_keeps_a_running_one() {
    let other_proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = other_proxy.local_addr().unwrap().port().to_string();
    let mut other_proxy = Some(other_proxy);
    for running in [true, false] {
        if !running {
            other_proxy.take();
        }
        for quitting in [true, false] {
            let f = DevicesFixture::new(DevicesFixtureOpts {
                direct_network: true,
                captured: true,
                ..Default::default()
            });
            let previous = json!({ "enabled": true, "host": "127.0.0.1", "port": port });
            std::fs::write(
                f.dir.path.join("device-proxy-state.json"),
                json!({ "mac:Wi-Fi": { "web": previous, "secureweb": previous } }).to_string(),
            )
            .unwrap();
            if quitting {
                let q = f.service.prepare_quit().await.unwrap();
                assert!(q.errors.is_empty(), "{:?}", q.errors);
            } else {
                f.service
                    .perform(DeviceActionInput {
                        action: "mac-restore-proxy".into(),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
            }
            for kind in ["web", "secureweb"] {
                assert_eq!(
                    f.proxy_state("Wi-Fi", kind),
                    SavedProxyEndpoint {
                        enabled: running,
                        host: "127.0.0.1".into(),
                        port: port.clone(),
                    },
                    "running={running} quitting={quitting}"
                );
            }
        }
    }
}

#[tokio::test]
async fn monitoring_leaves_the_mac_alone_until_streamglass_is_listening() {
    let listening = Arc::new(AtomicBool::new(true));
    let f = DevicesFixture::new(DevicesFixtureOpts {
        direct_network: true,
        listening: Arc::clone(&listening),
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    f.service.prepare_quit().await.unwrap();

    // Relaunch while another app holds the port.
    listening.store(false, Ordering::SeqCst);
    let next = f.restart();
    next.restore_monitor(false).await.unwrap();
    next.reconcile_monitor(false).await.unwrap();
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "previous.example");

    // Once the port is ours, the next periodic check captures the Mac again.
    listening.store(true, Ordering::SeqCst);
    next.reconcile_monitor(false).await.unwrap();
    assert_eq!(f.proxy_state("Wi-Fi", "web").host, "127.0.0.1");
}

/// IT or the user pointed the Mac at Streamglass, and this account may not change that.
#[tokio::test]
async fn quitting_is_silent_when_the_proxy_was_configured_outside_streamglass() {
    let f = DevicesFixture::new(DevicesFixtureOpts {
        captured: true,
        groups: Some("staff".into()),
        ..Default::default()
    });
    f.service
        .perform(DeviceActionInput {
            action: "mac-enable-proxy".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(f.service.monitor_status().await.unwrap().monitor_enabled);
    let q = f.service.prepare_quit().await.unwrap();
    assert!(q.errors.is_empty(), "{:?}", q.errors);
    assert!(q.remaining_proxy_targets.is_empty());
    assert!(!f.asked_for_password());
}
