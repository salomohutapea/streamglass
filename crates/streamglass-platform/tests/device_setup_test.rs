use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use streamglass_platform::adb_pairing::{AdbPairingManager, PairingState, parse_mdns};
use streamglass_platform::device_inventory::{
    AdbDeviceRow, AdbDeviceState, AndroidImage, AndroidTransport, MetroFuture, MetroProbeResult,
    MetroProber, classify_android, endpoint_host, metro_status, parse_adb_devices, parse_getprop,
    probe_metro_with,
};
use streamglass_platform::device_setup::{
    BoxFuture, DeviceConnectRequest, DeviceHostBridge, DevicePlatform, DeviceSetupOptionsPatch,
    DeviceSetupService, LanInfo, MetroMode, SystemCaAction, system_ca_script,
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

fn synthetic_pem() -> String {
    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 128 {
            out.push(len as u8);
        } else {
            out.push(0x81);
            out.push(len as u8);
        }
        out.extend_from_slice(content);
        out
    }
    let mut atv = der_tlv(0x06, &[0x55, 0x04, 0x03]);
    atv.extend_from_slice(&der_tlv(0x0c, b"Synthetic Fixture"));
    let subject = der_tlv(0x30, &der_tlv(0x31, &der_tlv(0x30, &atv)));
    let version = der_tlv(0xa0, &der_tlv(0x02, &[0x02]));
    let serial = der_tlv(0x02, &[0x01]);
    let sig_alg = der_tlv(
        0x30,
        &der_tlv(
            0x06,
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b],
        ),
    );
    let time_val = der_tlv(0x17, b"260101000000Z");
    let mut val_inner = time_val.clone();
    val_inner.extend_from_slice(&time_val);
    let validity = der_tlv(0x30, &val_inner);
    let mut tbs_inner = Vec::new();
    tbs_inner.extend_from_slice(&version);
    tbs_inner.extend_from_slice(&serial);
    tbs_inner.extend_from_slice(&sig_alg);
    tbs_inner.extend_from_slice(&subject);
    tbs_inner.extend_from_slice(&validity);
    tbs_inner.extend_from_slice(&subject);
    tbs_inner.extend_from_slice(&der_tlv(0x30, &[]));
    let mut cert_inner = der_tlv(0x30, &tbs_inner);
    cert_inner.extend_from_slice(&sig_alg);
    cert_inner.extend_from_slice(&der_tlv(0x03, &[0x00, 0x01]));
    let cert_der = der_tlv(0x30, &cert_inner);
    format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        BASE64.encode(&cert_der)
    )
}

#[derive(Clone)]
struct DeviceFixtureSpec {
    serial: &'static str,
    image: AndroidImage,
    transport: AndroidTransport,
    rootable: bool,
    props: HashMap<String, String>,
}

fn fixture_specs() -> Vec<DeviceFixtureSpec> {
    vec![
        DeviceFixtureSpec {
            serial: "emulator-5554",
            image: AndroidImage::GoogleApis,
            transport: AndroidTransport::Emulator,
            rootable: true,
            props: HashMap::new(),
        },
        DeviceFixtureSpec {
            serial: "emulator-5556",
            image: AndroidImage::GooglePlay,
            transport: AndroidTransport::Emulator,
            rootable: false,
            props: HashMap::from([
                ("ro.product.name".into(), "sdk_gphone64_arm64".into()),
                ("ro.build.flavor".into(), "sdk_gphone64_arm64-user".into()),
                ("ro.build.version.sdk".into(), "36".into()),
                ("ro.build.type".into(), "user".into()),
                ("ro.debuggable".into(), "0".into()),
            ]),
        },
        DeviceFixtureSpec {
            serial: "R5CT1234ABC",
            image: AndroidImage::Unknown,
            transport: AndroidTransport::Usb,
            rootable: false,
            props: HashMap::from([
                ("ro.product.name".into(), "example".into()),
                ("ro.build.type".into(), "user".into()),
                ("ro.debuggable".into(), "0".into()),
            ]),
        },
        DeviceFixtureSpec {
            serial: "adb-example._adb-tls-connect._tcp",
            image: AndroidImage::Unknown,
            transport: AndroidTransport::Wifi,
            rootable: false,
            props: HashMap::from([
                ("ro.product.name".into(), "example".into()),
                ("ro.build.type".into(), "user".into()),
                ("ro.debuggable".into(), "0".into()),
            ]),
        },
    ]
}

fn format_props(extra: &HashMap<String, String>, api: Option<u32>) -> String {
    let mut map: HashMap<String, String> = HashMap::from([
        ("ro.product.model".into(), "Example Phone".into()),
        ("ro.build.version.sdk".into(), "35".into()),
        ("ro.build.version.release".into(), "15".into()),
        ("ro.build.type".into(), "userdebug".into()),
        ("ro.debuggable".into(), "1".into()),
        ("ro.product.name".into(), "sdk_gphone64_arm64".into()),
    ]);
    for (k, v) in extra {
        map.insert(k.clone(), v.clone());
    }
    if let Some(a) = api {
        map.insert("ro.build.version.sdk".into(), a.to_string());
    }
    map.into_iter()
        .map(|(k, v)| format!("[{k}]: [{v}]"))
        .collect::<Vec<_>>()
        .join("\n")
}

struct MockBridge {
    state: Arc<Mutex<Map<String, Value>>>,
    mac_enabled: Arc<AtomicBool>,
    /// Mac proxy changes fail as a missing permission (standard account).
    proxy_denied: Arc<AtomicBool>,
    lan_enabled: Arc<AtomicBool>,
    queue: Arc<tokio::sync::Mutex<()>>,
}

impl DeviceHostBridge for MockBridge {
    fn adb_path(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { Some("/mock/adb".to_string()) })
    }

    fn read_state(&self) -> BoxFuture<'_, Result<Map<String, Value>, PlatformError>> {
        let s = self.state.lock().clone();
        Box::pin(async move { Ok(s) })
    }

    fn save_state(&self, state: Map<String, Value>) -> BoxFuture<'_, Result<(), PlatformError>> {
        *self.state.lock() = state;
        Box::pin(async { Ok(()) })
    }

    fn perform_mac_proxy_action(
        &self,
        action: &str,
        _only_owned: bool,
        _network_only: bool,
    ) -> BoxFuture<'_, Result<(), PlatformError>> {
        if action == "mac-enable-proxy" && self.proxy_denied.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(PlatformError::ProxyPermission(
                    "This account cannot change system proxy settings.".into(),
                ))
            });
        }
        self.mac_enabled
            .store(action == "mac-enable-proxy", Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn ensure_proxy_listening(&self) -> BoxFuture<'_, Result<(), PlatformError>> {
        Box::pin(async { Ok(()) })
    }

    fn get_lan_info(&self) -> BoxFuture<'_, Result<LanInfo, PlatformError>> {
        let enabled = self.lan_enabled.load(Ordering::SeqCst);
        Box::pin(async move {
            Ok(LanInfo {
                enabled,
                address: Some("192.168.1.20".into()),
                setup_url: None,
            })
        })
    }

    fn mac_monitor_enabled(&self) -> BoxFuture<'_, Result<bool, PlatformError>> {
        let enabled = self.mac_enabled.load(Ordering::SeqCst);
        Box::pin(async move { Ok(enabled) })
    }

    fn action_queue(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.queue
    }
}

struct MockMetro(bool);
impl MetroProber for MockMetro {
    fn probe(&self) -> MetroFuture<'_> {
        let v = self.0;
        Box::pin(async move { v })
    }
}

struct SetupFixture {
    _dir: TempDir,
    service: DeviceSetupService,
    runner: MockCommandRunner,
    settings: Arc<Mutex<HashMap<String, String>>>,
    reverses: Arc<Mutex<HashMap<String, String>>>,
    state: Arc<Mutex<Map<String, Value>>>,
    online: Arc<AtomicBool>,
    sim: Arc<AtomicBool>,
    uid: Arc<Mutex<String>>,
    boot_id: Arc<Mutex<String>>,
    booted: Arc<Mutex<String>>,
    fail_system_ca: Arc<AtomicBool>,
    mac_enabled: Arc<AtomicBool>,
    proxy_denied: Arc<AtomicBool>,
    req: DeviceConnectRequest,
}

impl SetupFixture {
    fn new(
        spec: DeviceFixtureSpec,
        lan: bool,
        metro: bool,
        existing_reverse: Option<&str>,
        api: Option<u32>,
    ) -> Self {
        let dir = TempDir::new("sg-device-test");
        let cert_path = dir.path.join("fixture.pem");
        std::fs::write(&cert_path, synthetic_pem()).unwrap();

        let settings = Arc::new(Mutex::new(HashMap::from([
            ("http_proxy".into(), "previous.example:3128".into()),
            ("global_http_proxy_port".into(), "0".into()),
            (
                "global_http_proxy_exclusion_list".into(),
                "localhost".into(),
            ),
        ])));
        let reverses = Arc::new(Mutex::new(HashMap::new()));
        if let Some(rev) = existing_reverse {
            reverses.lock().insert("tcp:8081".into(), rev.into());
        }
        let state = Arc::new(Mutex::new(Map::new()));
        let online = Arc::new(AtomicBool::new(true));
        let sim = Arc::new(AtomicBool::new(false));
        let uid = Arc::new(Mutex::new("2000".to_string()));
        let boot_id = Arc::new(Mutex::new("boot-1".to_string()));
        let booted = Arc::new(Mutex::new("1".to_string()));
        let fail_system_ca = Arc::new(AtomicBool::new(false));
        let mac_enabled = Arc::new(AtomicBool::new(false));
        let lan_enabled = Arc::new(AtomicBool::new(lan));

        let serial = spec.serial.to_string();
        let props_text = format_props(&spec.props, api);

        let runner = {
            let serial = serial.clone();
            let online = Arc::clone(&online);
            let sim = Arc::clone(&sim);
            let uid = Arc::clone(&uid);
            let boot_id = Arc::clone(&boot_id);
            let booted = Arc::clone(&booted);
            let fail_system_ca = Arc::clone(&fail_system_ca);
            let settings = Arc::clone(&settings);
            let reverses = Arc::clone(&reverses);
            MockCommandRunner::from_sync(move |_file, args, _env| {
                if args.first().map(String::as_str) == Some("devices") {
                    return Ok(CommandOutput::ok(if online.load(Ordering::SeqCst) {
                        format!("{serial} device model:Example")
                    } else {
                        String::new()
                    }));
                }
                if args.first().map(String::as_str) == Some("simctl") {
                    if args.iter().any(|a| a == "list") {
                        let body = if sim.load(Ordering::SeqCst) {
                            json!({ "devices": { "iOS": [{ "udid": "ABC-123", "name": "Example", "state": "Booted" }] } })
                        } else {
                            json!({ "devices": { "iOS": [] } })
                        };
                        return Ok(CommandOutput::ok(body.to_string()));
                    }
                    return Ok(CommandOutput::ok(""));
                }

                let a = if args.len() > 2 { &args[2..] } else { &[] };
                match a.first().map(String::as_str) {
                    Some("emu") => Ok(CommandOutput::ok("Example_AVD\nOK")),
                    Some("root") => {
                        let mut u = uid.lock();
                        if *u != "0" {
                            reverses.lock().clear();
                        }
                        *u = "0".into();
                        Ok(CommandOutput::ok("restarting adbd as root"))
                    }
                    Some("unroot") => {
                        *uid.lock() = "2000".into();
                        reverses.lock().clear();
                        Ok(CommandOutput::ok("restarting adbd as non root"))
                    }
                    Some("reverse") => {
                        let sub = a.get(1).map(String::as_str);
                        if sub == Some("--list") {
                            let list = reverses
                                .lock()
                                .iter()
                                .map(|(from, to)| format!("{serial} {from} {to}"))
                                .collect::<Vec<_>>()
                                .join("\n");
                            Ok(CommandOutput::ok(list))
                        } else if sub == Some("--remove") {
                            if let Some(k) = a.get(2) {
                                reverses.lock().remove(k);
                            }
                            Ok(CommandOutput::ok(""))
                        } else if sub == Some("--no-rebind") {
                            let from = a[2].clone();
                            let to = a[3].clone();
                            let mut rev = reverses.lock();
                            if rev.contains_key(&from) {
                                return Err(PlatformError::Command("already bound".into()));
                            }
                            rev.insert(from, to);
                            Ok(CommandOutput::ok(""))
                        } else {
                            reverses.lock().insert(a[1].clone(), a[2].clone());
                            Ok(CommandOutput::ok(""))
                        }
                    }
                    Some("shell") => {
                        let s1 = a.get(1).map(String::as_str);
                        if s1 == Some("id") {
                            return Ok(CommandOutput::ok(uid.lock().clone()));
                        }
                        if s1 == Some("cat")
                            && a.get(2).map(String::as_str)
                                == Some("/proc/sys/kernel/random/boot_id")
                        {
                            return Ok(CommandOutput::ok(boot_id.lock().clone()));
                        }
                        if s1 == Some("getprop")
                            && a.get(2).map(String::as_str) == Some("sys.boot_completed")
                        {
                            return Ok(CommandOutput::ok(booted.lock().clone()));
                        }
                        if s1 == Some("sh") && fail_system_ca.load(Ordering::SeqCst) {
                            return Err(PlatformError::Command("mount failed".into()));
                        }
                        if s1 == Some("getprop") {
                            return Ok(CommandOutput::ok(props_text.clone()));
                        }
                        if s1 == Some("settings") {
                            let op = a.get(2).map(String::as_str);
                            let key = &a[4];
                            if op == Some("get") {
                                return Ok(CommandOutput::ok(
                                    settings
                                        .lock()
                                        .get(key)
                                        .cloned()
                                        .unwrap_or_else(|| "null".into()),
                                ));
                            } else if op == Some("delete") {
                                settings.lock().remove(key);
                            } else if op == Some("put") {
                                let val = a[5].trim_matches('\'').to_string();
                                settings.lock().insert(key.clone(), val);
                            }
                        }
                        Ok(CommandOutput::ok(""))
                    }
                    _ => Ok(CommandOutput::ok("")),
                }
            })
        };

        let proxy_denied = Arc::new(AtomicBool::new(false));
        let bridge = Arc::new(MockBridge {
            state: Arc::clone(&state),
            mac_enabled: Arc::clone(&mac_enabled),
            proxy_denied: Arc::clone(&proxy_denied),
            lan_enabled,
            queue: Arc::new(tokio::sync::Mutex::new(())),
        });
        let now = Arc::new(AtomicI64::new(1_000_000));
        let service = DeviceSetupService::new(
            dir.path.clone(),
            cert_path,
            9090,
            Arc::new(runner.clone()),
            bridge,
            Arc::new(MockMetro(metro)),
            Arc::new(|_| {}),
            Arc::new(move || now.fetch_add(1, Ordering::SeqCst)),
        );

        Self {
            _dir: dir,
            service,
            runner,
            settings,
            reverses,
            state,
            online,
            sim,
            uid,
            boot_id,
            booted,
            fail_system_ca,
            mac_enabled,
            proxy_denied,
            req: DeviceConnectRequest {
                platform: DevicePlatform::Android,
                id: serial,
                metro: None,
            },
        }
    }

    fn reboot(&self) {
        *self.boot_id.lock() = "boot-2".into();
        *self.uid.lock() = "2000".into();
        self.reverses.lock().clear();
    }
}

#[test]
fn adb_long_listing_parses_only_safe_serials_and_known_states() {
    let rows = parse_adb_devices(
        "List of devices attached\nemulator-5554 device product:sdk model:Example_Phone transport_id:1\nR5CT1234ABC unauthorized usb:1\n192.168.1.20:37001 offline\nbad;serial device\n",
    );
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].serial, "emulator-5554");
    assert_eq!(rows[0].state, AdbDeviceState::Device);
    assert_eq!(rows[0].model.as_deref(), Some("Example Phone"));
    assert_eq!(rows[1].serial, "R5CT1234ABC");
    assert_eq!(rows[1].state, AdbDeviceState::Unauthorized);
    assert_eq!(rows[2].serial, "192.168.1.20:37001");
    assert_eq!(rows[2].state, AdbDeviceState::Offline);
}

#[test]
fn getprop_classification_covers_all_device_variants() {
    for spec in fixture_specs() {
        let props = parse_getprop(&format_props(&spec.props, None));
        let device = classify_android(
            &AdbDeviceRow {
                serial: spec.serial.into(),
                state: AdbDeviceState::Device,
                model: None,
            },
            &props,
            Some("Example AVD"),
        );
        assert_eq!(device.image, spec.image);
        assert_eq!(device.transport, spec.transport);
        assert_eq!(device.rootable, spec.rootable);
        let expected_api: u32 = spec
            .props
            .get("ro.build.version.sdk")
            .and_then(|s| s.parse().ok())
            .unwrap_or(35);
        assert_eq!(device.api_level, Some(expected_api));
    }
}

#[test]
fn qemu_properties_and_address_serial_identify_emulators_and_wifi() {
    let emu = classify_android(
        &AdbDeviceRow {
            serial: "example".into(),
            state: AdbDeviceState::Device,
            model: None,
        },
        &HashMap::from([("ro.boot.qemu".into(), "1".into())]),
        None,
    );
    assert_eq!(format!("{:?}", emu.kind).to_lowercase(), "emulator");
    let wifi = classify_android(
        &AdbDeviceRow {
            serial: "192.168.1.20:37001".into(),
            state: AdbDeviceState::Device,
            model: None,
        },
        &HashMap::new(),
        None,
    );
    assert_eq!(wifi.transport, AndroidTransport::Wifi);
}

#[tokio::test]
async fn metro_requires_exact_status_and_bounded_fetch() {
    assert!(metro_status("packager-status:running\n"));
    assert!(!metro_status("<html>packager-status:running</html>"));
    assert!(
        probe_metro_with(|_, timeout| async move {
            assert_eq!(timeout, Duration::from_millis(650));
            Ok(MetroProbeResult {
                ok: true,
                body: "packager-status:running".into(),
            })
        })
        .await
    );
    assert!(
        !probe_metro_with(|_, _| async { Err(PlatformError::Command("offline".into())) }).await
    );
}

#[tokio::test]
async fn connect_and_revert_command_sequence_for_all_fixtures() {
    for spec in fixture_specs() {
        let f = SetupFixture::new(spec.clone(), true, true, None, None);
        let original = f.settings.lock().clone();
        let res = f.service.connect(f.req.clone()).await.unwrap();
        assert!(res.ok, "{}", res.message);
        let expected_proxy =
            (spec.transport == AndroidTransport::Emulator).then(|| "10.0.2.2:9090".to_string());
        assert_eq!(res.connection.proxy.value, expected_proxy);
        if spec.transport != AndroidTransport::Emulator {
            assert_eq!(res.connection.proxy.status, "pending");
            assert_eq!(*f.settings.lock(), original);
            assert!(
                !f.runner
                    .commands()
                    .iter()
                    .any(|c| c.args.contains(&"settings".into()) && c.args.contains(&"put".into()))
            );
        }
        assert_eq!(
            res.connection.cert.mode.as_deref(),
            Some(if spec.rootable { "system" } else { "user" })
        );
        assert_eq!(
            f.reverses.lock().contains_key("tcp:8081"),
            spec.transport != AndroidTransport::Wifi
        );
        assert!(!f.reverses.lock().contains_key("tcp:9090"));

        if spec.rootable {
            let cmd = f
                .runner
                .commands()
                .into_iter()
                .find(|c| c.args.contains(&"sh".into()))
                .unwrap();
            let script = cmd.args.last().unwrap();
            assert!(script.contains("nsenter"));
            assert!(script.contains("pidof zygote zygote64"));
            assert!(script.contains("mount -t tmpfs"));
        } else {
            let file = res.connection.cert.file.unwrap();
            assert!(file.starts_with("streamglass-ca-") && file.ends_with(".crt"));
            assert!(
                f.runner
                    .commands()
                    .iter()
                    .any(|c| c.args.contains(&format!("/sdcard/Download/{file}")))
            );
            assert!(
                !f.runner
                    .commands()
                    .iter()
                    .any(|c| c.args.iter().any(|v| v.ends_with("streamglass-ca.cer")))
            );
        }

        let before = f.runner.commands().len();
        let disc = f.service.disconnect(f.req.clone()).await.unwrap();
        assert!(disc.ok);
        assert_eq!(*f.settings.lock(), original);
        assert!(f.reverses.lock().is_empty());
        assert!(f.state.lock().is_empty());

        let after = &f.runner.commands()[before..];
        if spec.rootable {
            assert!(after.iter().any(|c| {
                c.args.contains(&"rm".into())
                    && c.args
                        .iter()
                        .any(|v| v.contains("/data/local/tmp/streamglass-"))
            }));
            assert!(after.iter().any(|c| c.args.contains(&"unroot".into())));
        } else {
            assert!(after.iter().any(|c| {
                c.args.contains(&"rm".into())
                    && c.args
                        .iter()
                        .any(|v| v.starts_with("/sdcard/Download/streamglass-ca-"))
            }));
            assert!(!after.iter().any(|c| c.args.contains(&"unroot".into())));
        }
    }
}

#[tokio::test]
async fn rootable_emulator_reverses_are_created_after_adb_root_restarts_adbd() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    assert!(f.service.connect(f.req.clone()).await.unwrap().ok);
    let cmds = f.runner.commands();
    let root_idx = cmds
        .iter()
        .position(|c| c.args.get(2).map(String::as_str) == Some("root"))
        .unwrap();
    let rev_idx = cmds
        .iter()
        .position(|c| {
            c.args.get(2).map(String::as_str) == Some("reverse")
                && c.args.get(3).map(String::as_str) == Some("--no-rebind")
        })
        .unwrap();
    assert!(rev_idx > root_idx);
}

#[tokio::test]
async fn api_33_uses_system_overlay_without_conscrypt_namespace_changes() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, Some(33));
    assert!(f.service.connect(f.req.clone()).await.unwrap().ok);
    let cmd = f
        .runner
        .commands()
        .into_iter()
        .find(|c| c.args.contains(&"sh".into()))
        .unwrap();
    let script = cmd.args.last().unwrap();
    assert!(script.contains("mount -t tmpfs"));
    assert!(!script.contains("nsenter") && !script.contains("apex"));
}

#[tokio::test]
async fn wifi_refuses_lan_disabled_setup_before_device_mutations() {
    let f = SetupFixture::new(fixture_specs()[3].clone(), false, true, None, None);
    let res = f.service.connect(f.req.clone()).await.unwrap();
    assert!(!res.ok);
    assert!(res.message.contains("Enable local network access"));
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"push".into()) || c.args.contains(&"put".into()))
    );
}

#[tokio::test]
async fn metro_off_leaves_existing_reverses_intact_and_metadata_cached() {
    let f = SetupFixture::new(
        fixture_specs()[0].clone(),
        true,
        false,
        Some("tcp:8081"),
        None,
    );
    f.service.inventory().await.unwrap();
    f.service.inventory().await.unwrap();
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.args.contains(&"getprop".into()))
            .count(),
        1
    );
    let res = f.service.connect(f.req.clone()).await.unwrap();
    assert_eq!(res.connection.metro.status, "off");
    f.service.disconnect(f.req.clone()).await.unwrap();
    assert_eq!(
        f.reverses.lock().get("tcp:8081").map(String::as_str),
        Some("tcp:8081")
    );
}

#[tokio::test]
async fn external_proxy_changes_survive_disconnect() {
    let f = SetupFixture::new(fixture_specs()[2].clone(), true, true, None, None);
    f.service.connect(f.req.clone()).await.unwrap();
    f.settings
        .lock()
        .insert("http_proxy".into(), "other.example:9999".into());
    f.service.disconnect(f.req.clone()).await.unwrap();
    assert_eq!(
        f.settings.lock().get("http_proxy").map(String::as_str),
        Some("other.example:9999")
    );
}

#[tokio::test]
async fn quit_restores_android_and_options_persist_in_profile() {
    let f = SetupFixture::new(fixture_specs()[2].clone(), true, true, None, None);
    f.service
        .set_options(DeviceSetupOptionsPatch {
            metro_mode: Some(MetroMode::Off),
            reapply: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    f.service.connect(f.req.clone()).await.unwrap();
    let res = f.service.revert_all().await.unwrap();
    assert!(res.ok);
    assert_eq!(
        f.settings.lock().get("http_proxy").map(String::as_str),
        Some("previous.example:3128")
    );
}

#[tokio::test]
async fn simulator_connect_uses_keychain_and_existing_mac_proxy_path() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    f.sim.store(true, Ordering::SeqCst);
    let req = DeviceConnectRequest {
        platform: DevicePlatform::IosSimulator,
        id: "ABC-123".into(),
        metro: None,
    };
    assert!(f.service.connect(req.clone()).await.unwrap().ok);
    assert!(f.mac_enabled.load(Ordering::SeqCst));
    assert!(f.runner.commands().iter().any(|c| {
        c.args
            .join(" ")
            .contains("simctl keychain ABC-123 add-root-cert")
    }));
    f.service.disconnect(req).await.unwrap();
    assert!(!f.mac_enabled.load(Ordering::SeqCst));
}

#[tokio::test]
async fn simulator_connect_without_proxy_permission_asks_for_manual_proxy() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    f.sim.store(true, Ordering::SeqCst);
    f.proxy_denied.store(true, Ordering::SeqCst);
    let req = DeviceConnectRequest {
        platform: DevicePlatform::IosSimulator,
        id: "ABC-123".into(),
        metro: None,
    };
    let res = f.service.connect(req.clone()).await.unwrap();
    assert!(res.ok, "a missing permission is not a setup failure");
    assert_eq!(res.connection.proxy.status, "manual");
    assert_eq!(res.connection.cert.status, "ok");
    assert!(
        res.message
            .contains("Set the Mac proxy to 127.0.0.1:9090 manually")
    );
    assert!(!res.message.contains("cannot change"));
    assert!(!f.mac_enabled.load(Ordering::SeqCst));
    // The setup is saved, so auto-connect does not keep retrying the proxy step.
    assert!(f.state.lock().contains_key("ios-simulator:ABC-123"));
    f.service.disconnect(req).await.unwrap();
}

#[tokio::test]
async fn simulator_reboot_requires_prepared_simulator_and_preserves_setup() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    f.sim.store(true, Ordering::SeqCst);
    let req = DeviceConnectRequest {
        platform: DevicePlatform::IosSimulator,
        id: "ABC-123".into(),
        metro: None,
    };

    assert!(
        f.service
            .reboot_simulator(req.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("install the certificate first")
    );
    assert!(
        f.service
            .reboot_simulator(DeviceConnectRequest {
                id: "booted".into(),
                ..req.clone()
            })
            .await
            .unwrap_err()
            .to_string()
            .contains("Select a booted iOS simulator")
    );
    assert!(
        f.service
            .reboot_simulator(f.req.clone())
            .await
            .unwrap_err()
            .to_string()
            .contains("Select a booted iOS simulator")
    );

    let boot_cmds = || -> Vec<Vec<String>> {
        f.runner
            .commands()
            .into_iter()
            .filter(|c| {
                c.program.ends_with("/xcrun")
                    && c.args.first().map(String::as_str) == Some("simctl")
                    && matches!(
                        c.args.get(1).map(String::as_str),
                        Some("reboot" | "bootstatus")
                    )
            })
            .map(|c| c.args)
            .collect()
    };
    assert!(boot_cmds().is_empty());

    let connected = f.service.connect(req.clone()).await.unwrap();
    assert!(connected.ok);
    let saved = f.state.lock().clone();
    let rebooted = f.service.reboot_simulator(req).await.unwrap();
    assert_eq!(
        boot_cmds(),
        vec![
            vec![
                "simctl".to_string(),
                "reboot".to_string(),
                "ABC-123".to_string()
            ],
            vec![
                "simctl".to_string(),
                "bootstatus".to_string(),
                "ABC-123".to_string()
            ],
        ]
    );
    assert_eq!(
        rebooted.inventory.ios_simulators[0].connection,
        Some(connected.connection)
    );
    assert_eq!(*f.state.lock(), saved);
    assert!(f.mac_enabled.load(Ordering::SeqCst));
}

#[test]
fn mdns_parser_filters_unrelated_services_and_unsafe_endpoints() {
    let parsed = parse_mdns(
        "streamglass-abc _adb-tls-pairing._tcp. 192.168.1.20:1234\nother _adb-tls-pairing._tcp. bad;:22",
        "_adb-tls-pairing._tcp",
        Some("streamglass-abc"),
    );
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].name, "streamglass-abc");
    assert_eq!(parsed[0].address, "192.168.1.20:1234");
}

#[test]
fn system_ca_script_validates_hash_and_api_34_restores_namespace_mounts() {
    assert!(system_ca_script("bad;", 35, SystemCaAction::Install).is_err());
    let rev = system_ca_script("1234abcd", 34, SystemCaAction::Revert).unwrap();
    assert!(rev.contains("nsenter") && rev.contains("umount"));
    let script_35 = system_ca_script("1234abcd", 35, SystemCaAction::Install).unwrap();
    assert!(script_35.contains("mount -t tmpfs -o mode=0755"));
    assert!(script_35.contains("chmod 755 /system/etc/security/cacerts"));
}

#[tokio::test]
async fn existing_metro_reverse_is_preserved_when_metro_is_requested() {
    let f = SetupFixture::new(
        fixture_specs()[0].clone(),
        true,
        true,
        Some("tcp:8081"),
        None,
    );
    assert!(f.service.connect(f.req.clone()).await.unwrap().ok);
    f.service.disconnect(f.req.clone()).await.unwrap();
    assert_eq!(
        f.reverses.lock().get("tcp:8081").map(String::as_str),
        Some("tcp:8081")
    );
}

#[tokio::test]
async fn conflicting_reverse_is_not_overwritten() {
    let f = SetupFixture::new(
        fixture_specs()[0].clone(),
        true,
        true,
        Some("tcp:9999"),
        None,
    );
    let res = f.service.connect(f.req.clone()).await.unwrap();
    assert!(!res.ok);
    assert!(res.message.contains("another tool"));
    f.service.disconnect(f.req.clone()).await.unwrap();
    assert_eq!(
        f.reverses.lock().get("tcp:8081").map(String::as_str),
        Some("tcp:9999")
    );
}

#[tokio::test]
async fn user_confirmation_and_reopen_maintain_separate_proxy_and_cert_states() {
    let f = SetupFixture::new(fixture_specs()[2].clone(), true, true, None, None);
    f.service.connect(f.req.clone()).await.unwrap();
    let inv = f.service.confirm(f.req.clone()).await.unwrap();
    let conn = inv.android[0].connection.as_ref().unwrap();
    assert_eq!(conn["cert"]["status"], "ok");
    assert_eq!(conn["proxy"]["status"], "pending");
    f.service.reopen(f.req.clone()).await.unwrap();
    assert_eq!(
        f.runner
            .commands()
            .iter()
            .filter(|c| c.args.contains(&"push".into()))
            .count(),
        2
    );
}

#[tokio::test]
async fn revert_on_quit_false_leaves_saved_proxy_and_reverse_ownership_intact() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    f.service
        .set_options(DeviceSetupOptionsPatch {
            revert_on_quit: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    f.service.connect(f.req.clone()).await.unwrap();
    // Use DeviceService::prepare_quit via SetupFixture's underlying DeviceSetupService option check:
    let inv = f.service.inventory().await.unwrap();
    assert!(!inv.options.revert_on_quit);
    assert_eq!(
        f.settings.lock().get("http_proxy").map(String::as_str),
        Some("10.0.2.2:9090")
    );
    assert!(
        f.state.lock()["android:emulator-5554"]
            .get("setup")
            .is_some()
    );
}

#[tokio::test]
async fn revert_all_finds_older_wifi_proxy_on_same_phone_over_usb() {
    let f = SetupFixture::new(fixture_specs()[2].clone(), true, true, None, None);
    let old = "android:192.0.2.40:43275".to_string();
    f.state.lock().insert(
        old,
        json!({
            "http_proxy": ":0",
            "global_http_proxy_host": "",
            "global_http_proxy_port": "0",
            "global_http_proxy_exclusion_list": "",
            "setup": { "transport": "wifi", "proxyValue": "192.0.2.20:9090", "reverses": [] }
        }),
    );
    f.settings
        .lock()
        .insert("http_proxy".into(), "192.0.2.20:9090".into());
    let inv = f.service.inventory().await.unwrap();
    assert_eq!(inv.android[0].has_saved_global_proxy, Some(true));
    assert!(f.service.revert_all().await.unwrap().ok);
    assert!(!f.settings.lock().contains_key("http_proxy"));
    assert!(f.state.lock().is_empty());
}

#[tokio::test]
async fn revert_all_never_guesses_between_two_old_wifi_snapshots_for_same_proxy() {
    let f = SetupFixture::new(fixture_specs()[2].clone(), true, true, None, None);
    let proxy_value = "192.0.2.20:9090";
    for id in ["192.0.2.40:43275", "192.0.2.41:49299"] {
        f.state.lock().insert(
            format!("android:{id}"),
            json!({
                "http_proxy": ":0",
                "setup": { "transport": "wifi", "proxyValue": proxy_value, "reverses": [] }
            }),
        );
    }
    f.settings
        .lock()
        .insert("http_proxy".into(), proxy_value.into());
    let res = f.service.revert_all().await.unwrap();
    assert!(!res.ok);
    assert!(
        res.message
            .contains("Unmatched Android restore records were kept")
    );
    assert_eq!(
        f.settings.lock().get("http_proxy").map(String::as_str),
        Some(proxy_value)
    );
    assert_eq!(f.state.lock().len(), 2);
}

#[tokio::test]
async fn reapply_reconnects_known_devices_and_auto_connect_remains_opt_in() {
    let f = SetupFixture::new(fixture_specs()[2].clone(), true, true, None, None);
    f.service.connect(f.req.clone()).await.unwrap();
    let pushes = || {
        f.runner
            .commands()
            .iter()
            .filter(|c| c.args.contains(&"push".into()))
            .count()
    };
    assert_eq!(pushes(), 1);
    f.online.store(false, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    f.online.store(true, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    assert_eq!(pushes(), 2);

    f.service
        .set_options(DeviceSetupOptionsPatch {
            reapply: Some(false),
            ..Default::default()
        })
        .await
        .unwrap();
    f.online.store(false, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    f.online.store(true, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    assert_eq!(pushes(), 2);
}

#[tokio::test]
async fn auto_connect_connects_newly_discovered_emulator_only_when_enabled() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    f.service.reconcile().await.unwrap();
    assert!(
        !f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"push".into()))
    );
    f.online.store(false, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    f.service
        .set_options(DeviceSetupOptionsPatch {
            auto_connect: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    f.online.store(true, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    assert!(
        f.runner
            .commands()
            .iter()
            .any(|c| c.args.contains(&"push".into()))
    );
}

#[test]
fn physical_phones_on_debuggable_builds_never_qualify_for_system_ca() {
    let props = HashMap::from([
        ("ro.product.name".into(), "example".into()),
        ("ro.build.type".into(), "userdebug".into()),
        ("ro.debuggable".into(), "1".into()),
        ("ro.build.version.sdk".into(), "35".into()),
    ]);
    assert!(
        !classify_android(
            &AdbDeviceRow {
                serial: "R5CT1234ABC".into(),
                state: AdbDeviceState::Device,
                model: None,
            },
            &props,
            None,
        )
        .rootable
    );
    assert!(
        !classify_android(
            &AdbDeviceRow {
                serial: "192.168.1.42:37115".into(),
                state: AdbDeviceState::Device,
                model: None,
            },
            &props,
            None,
        )
        .rootable
    );
}

#[test]
fn wireless_debugging_endpoints_expose_lan_address() {
    assert_eq!(
        endpoint_host("192.168.1.42:37115").as_deref(),
        Some("192.168.1.42")
    );
    assert_eq!(endpoint_host("[fe80::1]:37115").as_deref(), Some("fe80::1"));
    assert!(endpoint_host("adb-R5CT1234ABC-a1b2c3._adb-tls-connect._tcp").is_none());
    assert!(endpoint_host("emulator-5554").is_none());

    let wifi = classify_android(
        &AdbDeviceRow {
            serial: "192.168.1.42:37115".into(),
            state: AdbDeviceState::Device,
            model: None,
        },
        &HashMap::new(),
        None,
    );
    assert_eq!(wifi.transport, AndroidTransport::Wifi);
    assert_eq!(wifi.address.as_deref(), Some("192.168.1.42"));
}

#[tokio::test]
async fn revert_after_reboot_skips_cleared_mounts_reroots_for_cleanup_and_unroots() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    assert!(f.service.connect(f.req.clone()).await.unwrap().ok);
    f.reboot();
    let before = f.runner.commands().len();
    assert!(f.service.disconnect(f.req.clone()).await.unwrap().ok);
    let after = &f.runner.commands()[before..];
    assert!(
        !after
            .iter()
            .any(|c| c.args.contains(&"sh".into()) && c.args.last().unwrap().contains("umount"))
    );
    let root = after
        .iter()
        .position(|c| c.args.get(2).map(String::as_str) == Some("root"))
        .unwrap();
    let rm = after
        .iter()
        .position(|c| c.args.contains(&"rm".into()))
        .unwrap();
    let unroot = after
        .iter()
        .position(|c| c.args.get(2).map(String::as_str) == Some("unroot"))
        .unwrap();
    assert!(rm > root && unroot > rm);
    assert!(f.state.lock().is_empty());
}

#[tokio::test]
async fn reboot_reapply_waits_for_boot_completion_and_retries_failed_connect() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    assert!(f.service.connect(f.req.clone()).await.unwrap().ok);
    f.online.store(false, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    f.reboot();
    f.online.store(true, Ordering::SeqCst);
    *f.booted.lock() = "0".into();

    let count = || {
        f.runner
            .commands()
            .iter()
            .filter(|c| {
                c.args.get(2).map(String::as_str) == Some("push")
                    && c.args
                        .last()
                        .is_some_and(|v| v.starts_with("/data/local/tmp/"))
            })
            .count()
    };
    let pushed = count();
    f.service.reconcile().await.unwrap();
    assert_eq!(count(), pushed);

    *f.booted.lock() = "1".into();
    f.fail_system_ca.store(true, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    assert_eq!(count(), pushed + 1);

    f.fail_system_ca.store(false, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    assert_eq!(count(), pushed + 2);
    assert!(f.reverses.lock().contains_key("tcp:8081"));
    f.service.reconcile().await.unwrap();
    assert_eq!(count(), pushed + 2);
}

#[test]
fn system_ca_script_is_idempotent_on_same_boot() {
    let script = system_ca_script("c8750f0d", 35, SystemCaAction::Install).unwrap();
    let guard = script
        .find("if ! grep -q 'streamglass-ca-c8750f0d /system/etc/security/cacerts '")
        .unwrap();
    let copy = script
        .find("cp -a /apex/com.android.conscrypt/cacerts/.")
        .unwrap();
    assert!(copy > guard);
    assert_eq!(script.matches("mount -t tmpfs").count(), 1);
}

#[tokio::test]
async fn reapply_queued_before_revert_does_not_reconnect_afterwards() {
    let f = SetupFixture::new(fixture_specs()[0].clone(), true, true, None, None);
    assert!(f.service.connect(f.req.clone()).await.unwrap().ok);
    f.online.store(false, Ordering::SeqCst);
    f.service.reconcile().await.unwrap();
    f.reboot();
    f.online.store(true, Ordering::SeqCst);
    let (tick, revert) = tokio::join!(f.service.reconcile(), f.service.disconnect(f.req.clone()));
    tick.unwrap();
    revert.unwrap();
    f.service.reconcile().await.unwrap();
    assert!(f.state.lock().is_empty());
    assert_eq!(
        f.settings.lock().get("http_proxy").map(String::as_str),
        Some("previous.example:3128")
    );
    assert!(f.reverses.lock().is_empty());
}

#[tokio::test]
async fn adb_pairing_pairs_and_connects_matching_mdns_host() {
    let events = Arc::new(Mutex::new(Vec::<PairingState>::new()));
    let events_cl = Arc::clone(&events);
    let current_name = Arc::new(Mutex::new(String::new()));
    let name_cl = Arc::clone(&current_name);

    let runner = MockCommandRunner::from_sync(move |_file, args, _env| {
        if args == ["mdns", "services"] {
            let n = name_cl.lock().clone();
            return Ok(CommandOutput::ok(format!(
                "{n} _adb-tls-pairing._tcp. 192.168.1.42:37111\n\
                 adb-phone _adb-tls-connect._tcp. 192.168.1.42:37222\n\
                 other _adb-tls-connect._tcp. 192.168.1.99:37333\n"
            )));
        }
        if args.first().map(String::as_str) == Some("pair") {
            return Ok(CommandOutput::ok(
                "Successfully paired to 192.168.1.42:37111",
            ));
        }
        if args.first().map(String::as_str) == Some("connect") {
            assert_eq!(args[1], "192.168.1.42:37222");
            return Ok(CommandOutput::ok("connected to 192.168.1.42:37222"));
        }
        Ok(CommandOutput::ok(""))
    });

    let now = Arc::new(AtomicI64::new(1000));
    let now_cl = Arc::clone(&now);
    let pairing = AdbPairingManager::with_clock(
        Arc::new(runner),
        Arc::new(|| Box::pin(async { Some("/mock/adb".to_string()) })),
        Arc::new(move |st| events_cl.lock().push(st)),
        Arc::new(move || now_cl.load(Ordering::SeqCst)),
        Duration::from_secs(60),
    );

    let start = pairing.start().await.unwrap();
    *current_name.lock() = start.name.clone();
    assert!(start.qr_text.starts_with("WIFI:T:ADB;S:streamglass-"));

    pairing.tick().await;
    let recorded = events.lock().clone();
    assert!(matches!(recorded[0], PairingState::Waiting { .. }));
    assert!(matches!(recorded[1], PairingState::Paired { .. }));
    assert!(matches!(recorded[2], PairingState::Connected { .. }));
}
