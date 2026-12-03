use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use streamglass_platform::cert::{md5_digest, subject_hash_old};
use streamglass_platform::instance_lock::InstanceLock;
use streamglass_platform::runner::testing::MockCommandRunner;
use streamglass_platform::runner::{CommandOutput, CommandRunner, PlatformError};
use streamglass_platform::updater::{
    DEFAULT_CHECK_INTERVAL_MS, FetchReleaseFuture, GithubRelease, RELEASES_PREFIX, UpdateChecker,
    UpdateFetcher, UpdateInfo, compare_versions, is_update_check_enabled_with_env,
    parse_latest_release,
};
use streamglass_platform::workspaces::{
    MAX_STORAGE_BYTES, WorkspaceSaveInput, WorkspaceService, sanitize_workspace_filename,
};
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

#[tokio::test]
async fn workspaces_preserve_unsaved_configuration_exclude_runtime_settings_and_reload() {
    let dir = TempDir::new("sg-workspaces");
    let file = dir.path.join("workspaces.json");
    let current = Arc::new(Mutex::new(json!({
        "tlsDomains": ["one.example"],
        "rules": [],
        "folders": [],
        "trafficTools": {},
        "scenarios": { "rules": [] },
        "proxyEnabled": true,
        "token": "secret"
    })));

    let read_cfg = {
        let c = Arc::clone(&current);
        Arc::new(move || {
            let val = c.lock().clone();
            Box::pin(async move { Ok(val) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<Value, PlatformError>> + Send>,
                >
        })
    };
    let apply_cfg = {
        let c = Arc::clone(&current);
        Arc::new(move |val: Map<String, Value>| {
            *c.lock() = Value::Object(val);
            Box::pin(async { Ok(()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<(), PlatformError>> + Send>,
                >
        })
    };

    let service = WorkspaceService::open(file.clone(), read_cfg.clone(), apply_cfg.clone())
        .await
        .unwrap();
    let first = service
        .save(WorkspaceSaveInput {
            id: None,
            name: "One".into(),
        })
        .await
        .unwrap();
    let one = first.active_id.unwrap();

    current
        .lock()
        .as_object_mut()
        .unwrap()
        .insert("tlsDomains".into(), json!(["two.example"]));
    let second = service
        .save(WorkspaceSaveInput {
            id: None,
            name: "Two".into(),
        })
        .await
        .unwrap();
    let two = second.active_id.unwrap();

    current
        .lock()
        .as_object_mut()
        .unwrap()
        .insert("tlsDomains".into(), json!(["unsaved.example"]));
    service.load(&one).await.unwrap();
    assert_eq!(current.lock()["tlsDomains"], json!(["one.example"]));
    service.load(&two).await.unwrap();
    assert_eq!(current.lock()["tlsDomains"], json!(["unsaved.example"]));

    let disk = std::fs::read_to_string(&file).unwrap();
    assert!(!disk.contains("secret"));
    assert!(!disk.contains("proxyEnabled"));

    let reloaded = WorkspaceService::open(file.clone(), read_cfg, apply_cfg)
        .await
        .unwrap();
    assert_eq!(
        reloaded.list().await.active_id.as_deref(),
        Some(two.as_str())
    );

    assert!(service.rename(&one, "").await.is_err());
    service.rename(&one, "Renamed").await.unwrap();
    service.delete(&one).await.unwrap();
    assert_eq!(service.list().await.workspaces.len(), 1);
}

#[tokio::test]
async fn failed_apply_leaves_saved_workspaces_and_current_selection_unchanged() {
    let dir = TempDir::new("sg-workspaces-fail");
    let file = dir.path.join("workspaces.json");
    let current = Arc::new(Mutex::new(json!({ "tlsDomains": ["one.example"] })));

    let read_cfg = {
        let c = Arc::clone(&current);
        Arc::new(move || {
            let val = c.lock().clone();
            Box::pin(async move { Ok(val) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<Value, PlatformError>> + Send>,
                >
        })
    };
    let apply_cfg = Arc::new(|_val: Map<String, Value>| {
        Box::pin(async { Err(PlatformError::Command("Invalid configuration".into())) })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), PlatformError>> + Send>,
            >
    });

    let service = WorkspaceService::open(file, read_cfg, apply_cfg)
        .await
        .unwrap();
    let first = service
        .save(WorkspaceSaveInput {
            id: None,
            name: "One".into(),
        })
        .await
        .unwrap();
    *current.lock() = json!({ "tlsDomains": ["two.example"] });
    service
        .save(WorkspaceSaveInput {
            id: None,
            name: "Two".into(),
        })
        .await
        .unwrap();
    let before = service.list().await;
    let err = service
        .load(first.active_id.as_deref().unwrap())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("Invalid configuration"));
    assert_eq!(service.list().await, before);
    assert_eq!(current.lock()["tlsDomains"], json!(["two.example"]));
}

#[tokio::test]
async fn startup_rejects_oversized_sparse_storage_before_parsing() {
    let dir = TempDir::new("sg-workspaces-sparse");
    let file = dir.path.join("workspaces.json");
    let f = std::fs::File::create(&file).unwrap();
    f.set_len((MAX_STORAGE_BYTES + 1) as u64).unwrap();
    drop(f);

    let read_cfg = Arc::new(|| {
        Box::pin(async { Ok(json!({})) })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Value, PlatformError>> + Send>,
            >
    });
    let apply_cfg = Arc::new(|_| {
        Box::pin(async { Ok(()) })
            as std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<(), PlatformError>> + Send>,
            >
    });

    let err = match WorkspaceService::open(file, read_cfg, apply_cfg).await {
        Ok(_) => panic!("expected oversized file to fail"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("128 MiB aggregate"));
}

#[tokio::test]
async fn oversized_serialized_snapshots_preserve_previous_file_and_active_configuration() {
    let dir = TempDir::new("sg-workspaces-big");
    let file = dir.path.join("workspaces.json");
    let current = Arc::new(Mutex::new(json!({ "tlsDomains": ["safe.example"] })));

    let read_cfg = {
        let c = Arc::clone(&current);
        Arc::new(move || {
            let val = c.lock().clone();
            Box::pin(async move { Ok(val) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<Value, PlatformError>> + Send>,
                >
        })
    };
    let apply_cfg = {
        let c = Arc::clone(&current);
        Arc::new(move |val: Map<String, Value>| {
            *c.lock() = Value::Object(val);
            Box::pin(async { Ok(()) })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = Result<(), PlatformError>> + Send>,
                >
        })
    };

    let service = WorkspaceService::open(file.clone(), read_cfg, apply_cfg)
        .await
        .unwrap();
    service
        .save(WorkspaceSaveInput {
            id: None,
            name: "Safe".into(),
        })
        .await
        .unwrap();
    let previous = std::fs::read_to_string(&file).unwrap();
    let listing = service.list().await;

    // Control characters expand sixfold in JSON (\u0000); 23 MiB -> 138 MiB.
    let huge_script = "\0".repeat(23 * 1024 * 1024);
    *current.lock() = json!({
        "tlsDomains": ["current.example"],
        "rules": [{ "script": huge_script }]
    });
    let err = service
        .save(WorkspaceSaveInput {
            id: None,
            name: "Too large".into(),
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("128 MiB aggregate"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), previous);
    assert_eq!(service.list().await, listing);
    assert_eq!(current.lock()["tlsDomains"], json!(["current.example"]));
}

#[test]
fn workspace_filename_sanitization_strips_unsafe_characters() {
    assert_eq!(sanitize_workspace_filename("../../etc/passwd"), "etcpasswd");
    assert_eq!(
        sanitize_workspace_filename("  My API Profile  "),
        "My_API_Profile"
    );
    assert_eq!(sanitize_workspace_filename("..."), "workspace");
    assert_eq!(sanitize_workspace_filename(""), "workspace");
}

#[test]
fn updater_versions_compare_numerically_and_ignore_non_release_tags() {
    assert!(compare_versions("1.10.0", "1.9.9") > 0);
    assert!(compare_versions("v1.0.0", "1.0.1") < 0);
    assert_eq!(compare_versions("1.0.0", "1.0.0"), 0);
    assert_eq!(compare_versions("nightly", "1.0.0"), 0);
}

#[test]
fn updater_selects_the_highest_published_version() {
    let release = |tag: &str, draft| GithubRelease {
        draft,
        tag_name: Some(tag.into()),
    };
    let releases = [
        release("v9.0.0", true),
        release("vv8.0.0", false),
        release("v7.0.0-beta", false),
        release("rust-v3.0.0", true),
        release("rust-v2.0.0-beta", false),
        release("rust-vv2.0.0", false),
        release("rust-v1.10.0", false),
        release("rust-v1.9.9", false),
    ];
    assert_eq!(
        parse_latest_release(&releases, "1.0.0"),
        Some(UpdateInfo {
            version: "1.10.0".into(),
            url: format!("{RELEASES_PREFIX}tag/rust-v1.10.0"),
        })
    );
    assert_eq!(parse_latest_release(&releases, "1.10.0"), None);
    assert_eq!(parse_latest_release(&releases, "nightly"), None);

    let mixed = [
        release("rust-v1.1.6", false),
        release("v1.1.7", false),
        release("v1.1.5", false),
    ];
    assert_eq!(
        parse_latest_release(&mixed, "1.1.6"),
        Some(UpdateInfo {
            version: "1.1.7".into(),
            url: format!("{RELEASES_PREFIX}tag/v1.1.7"),
        })
    );
}

struct MockFetcher {
    calls: Arc<AtomicUsize>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

impl UpdateFetcher for MockFetcher {
    fn fetch_releases(&self) -> FetchReleaseFuture {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let fail = self.fail.load(Ordering::SeqCst);
        Box::pin(async move {
            if fail {
                return Err(PlatformError::Command("offline".into()));
            }
            Ok(vec![GithubRelease {
                draft: false,
                tag_name: Some("rust-v1.0.1".into()),
            }])
        })
    }
}

#[tokio::test]
async fn updater_checks_are_cached_and_failed_check_retries_after_ten_minutes() {
    let clock = Arc::new(AtomicI64::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fetcher = Arc::new(MockFetcher {
        calls: Arc::clone(&calls),
        fail: Arc::clone(&fail),
    });
    let clock_fn = {
        let c = Arc::clone(&clock);
        Arc::new(move || c.load(Ordering::SeqCst))
    };
    let checker = UpdateChecker::new("1.0.0", fetcher, clock_fn, DEFAULT_CHECK_INTERVAL_MS);

    assert_eq!(checker.check(false).await.unwrap().version, "1.0.1");
    checker.check(false).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    clock.fetch_add(7 * 60 * 60 * 1000, Ordering::SeqCst);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(checker.check(false).await, None);
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    clock.fetch_add(5 * 60 * 1000, Ordering::SeqCst);
    checker.check(false).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    clock.fetch_add(6 * 60 * 1000, Ordering::SeqCst);
    fail.store(false, Ordering::SeqCst);
    assert_eq!(checker.check(false).await.unwrap().version, "1.0.1");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[test]
fn update_check_guard_respects_packaged_and_env_disable_flag() {
    assert!(is_update_check_enabled_with_env(true, None));
    assert!(is_update_check_enabled_with_env(true, Some("0")));
    assert!(!is_update_check_enabled_with_env(true, Some("1")));
    assert!(!is_update_check_enabled_with_env(false, None));
}

#[test]
fn single_instance_lock_prevents_second_acquire_until_dropped() {
    let dir = TempDir::new("sg-lock");
    let lock_path = dir.path.join("streamglass.lock");
    let first = InstanceLock::try_acquire(&lock_path).unwrap();
    assert!(first.is_some());
    let second = InstanceLock::try_acquire(&lock_path).unwrap();
    assert!(second.is_none());
    drop(first);
    let third = InstanceLock::try_acquire(&lock_path).unwrap();
    assert!(third.is_some());
}

#[tokio::test]
async fn mock_command_runner_records_program_args_and_env() {
    let runner = MockCommandRunner::from_sync(|prog, args, env| {
        Ok(CommandOutput::ok(format!(
            "{prog} {} {:?}",
            args.join(" "),
            env
        )))
    });
    let out = runner
        .run_with_env("/usr/bin/env", &["--version"], &[("FOO", "bar")])
        .await
        .unwrap();
    assert!(out.stdout.contains("FOO"));
    assert_eq!(runner.commands().len(), 1);
    assert_eq!(runner.argvs()[0], vec!["/usr/bin/env", "--version"]);
}

fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let len = content.len();
    if len < 128 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        out.push(0x82);
        out.push((len >> 8) as u8);
        out.push(len as u8);
    }
    out.extend_from_slice(content);
    out
}

#[test]
fn rfc1321_md5_and_subject_hash_old_match_der_specification() {
    let hex = |d: [u8; 16]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
    assert_eq!(hex(md5_digest(b"")), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex(md5_digest(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        hex(md5_digest(b"message digest")),
        "f96b697d7cb7938d525a2f31aaf161d0"
    );

    // Build a synthetic DER X.509 certificate:
    // Subject = SEQUENCE { SET { SEQUENCE { OID(2.5.4.3), UTF8String("Synthetic Fixture") } } }
    let oid_cn = der_tlv(0x06, &[0x55, 0x04, 0x03]);
    let cn_val = der_tlv(0x0c, b"Synthetic Fixture");
    let mut atv = oid_cn;
    atv.extend_from_slice(&cn_val);
    let rdn = der_tlv(0x31, &der_tlv(0x30, &atv));
    let subject = der_tlv(0x30, &rdn);

    let version = der_tlv(0xa0, &der_tlv(0x02, &[0x02])); // v3
    let serial = der_tlv(0x02, &[0x01]);
    let sig_alg = der_tlv(
        0x30,
        &der_tlv(
            0x06,
            &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b],
        ),
    );
    let issuer = subject.clone();
    let time_val = der_tlv(0x17, b"260101000000Z");
    let mut validity_inner = time_val.clone();
    validity_inner.extend_from_slice(&time_val);
    let validity = der_tlv(0x30, &validity_inner);
    let spki = der_tlv(0x30, &[]);

    let mut tbs_inner = Vec::new();
    tbs_inner.extend_from_slice(&version);
    tbs_inner.extend_from_slice(&serial);
    tbs_inner.extend_from_slice(&sig_alg);
    tbs_inner.extend_from_slice(&issuer);
    tbs_inner.extend_from_slice(&validity);
    tbs_inner.extend_from_slice(&subject);
    tbs_inner.extend_from_slice(&spki);
    let tbs = der_tlv(0x30, &tbs_inner);

    let mut cert_inner = tbs;
    cert_inner.extend_from_slice(&sig_alg);
    cert_inner.extend_from_slice(&der_tlv(0x03, &[0x00, 0x01]));
    let cert_der = der_tlv(0x30, &cert_inner);

    let pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        BASE64.encode(&cert_der)
    );
    let expected_digest = md5_digest(&subject);
    let expected = format!(
        "{:08x}",
        u32::from_le_bytes([
            expected_digest[0],
            expected_digest[1],
            expected_digest[2],
            expected_digest[3]
        ])
    );
    assert_eq!(subject_hash_old(&pem).unwrap(), expected);
    assert!(
        subject_hash_old("PRIVATE KEY")
            .unwrap_err()
            .to_string()
            .contains("Public")
    );
}
