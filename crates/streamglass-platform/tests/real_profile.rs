//! Reads a real app on a running emulator and simulator. Skipped unless asked for:
//! `SG_REAL_ANDROID_APP=<package> SG_REAL_IOS_APP=<bundle> cargo test -p streamglass-platform
//! --test real_profile -- --ignored --nocapture`. It only reads; it changes nothing on the device.

use std::sync::Arc;

use streamglass_platform::device_control::{DeviceHub, DeviceKind};
use streamglass_platform::runner::TokioCommandRunner;

async fn first_booted(hub: &DeviceHub, kind: DeviceKind) -> Option<String> {
    hub.catalog()
        .await
        .devices
        .into_iter()
        .find(|d| d.kind == kind && d.state.is_booted())
        .map(|d| d.id)
}

#[tokio::test]
#[ignore = "needs a running emulator and simulator"]
async fn real_apps_can_be_read() {
    let dir = std::env::temp_dir().join("sg-real-profile");
    let hub = DeviceHub::for_host(&dir, Arc::new(TokioCommandRunner));
    if let Ok(app) = std::env::var("SG_REAL_ANDROID_APP") {
        let id = first_booted(&hub, DeviceKind::AndroidEmulator)
            .await
            .expect("a running Android emulator");
        for _ in 0..3 {
            let sample = hub.profile(&id, &app).await.expect("android reading");
            println!("android {app}: {sample:?}");
            assert!(sample.memory_bytes > 1024 * 1024);
        }
    }
    if let Ok(app) = std::env::var("SG_REAL_IOS_APP") {
        let id = first_booted(&hub, DeviceKind::IosSimulator)
            .await
            .expect("a running iPhone simulator");
        for _ in 0..3 {
            let sample = hub.profile(&id, &app).await.expect("ios reading");
            println!("ios {app}: {sample:?}");
            assert!(sample.memory_bytes > 1024 * 1024);
        }
    }
}
