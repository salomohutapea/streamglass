//! Device-first shell: reads the device catalog and runs typed device actions through the bridge.
//! The engine validates every action; this module only tracks what is running and reports back.

use gpui_kit::{App, AppContext as _};
use streamglass_platform::device_control::{Capability, DeviceAction};

use super::common;
use crate::bridge::{BridgeResult, Toast};
use crate::{SharedBridge, store};

/// Saved screenshots and recordings listed on the Overview.
pub const MEDIA_LIMIT: usize = 6;

pub(crate) fn spawn<T: Send + 'static>(
    cx: &mut App,
    op: impl FnOnce(SharedBridge) -> BridgeResult<T> + Send + 'static,
    done: impl FnOnce(BridgeResult<T>, &mut App) + 'static,
) {
    let bridge = crate::bridge(cx);
    cx.spawn(async move |cx| {
        let result = cx.background_spawn(async move { op(bridge) }).await;
        cx.update(|cx| done(result, cx));
    })
    .detach();
}

/// How often a waiting panel checks whether a long job finished.
const LONG_JOB_CHECK: std::time::Duration = std::time::Duration::from_millis(250);

/// Run `job` on a thread of its own and return where its result will arrive. Long jobs such
/// as installs must not hold one of the few shared background threads, which short device
/// calls (live screen frames, logs) depend on.
pub(crate) fn run_on_own_thread<T: Send + 'static>(
    name: &str,
    job: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<std::sync::mpsc::Receiver<Result<T, String>>> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                .map_err(|_| "The job stopped unexpectedly".to_string());
            let _ = tx.send(outcome);
        })?;
    Ok(rx)
}

/// Like `spawn`, for calls that can take minutes: the call gets its own thread.
pub(crate) fn spawn_long<T: Send + 'static>(
    cx: &mut App,
    op: impl FnOnce(SharedBridge) -> BridgeResult<T> + Send + 'static,
    done: impl FnOnce(BridgeResult<T>, &mut App) + 'static,
) {
    let bridge = crate::bridge(cx);
    let started = run_on_own_thread("streamglass-long-job", move || op(bridge));
    cx.spawn(async move |cx| {
        let result = match started {
            Ok(rx) => loop {
                match rx.try_recv() {
                    Ok(outcome) => {
                        break outcome
                            .unwrap_or_else(|e| Err(crate::bridge::BridgeError::Internal(e)));
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {
                        cx.background_executor().timer(LONG_JOB_CHECK).await;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        break Err(crate::bridge::BridgeError::Internal(
                            "The job stopped unexpectedly".into(),
                        ));
                    }
                }
            },
            Err(e) => Err(crate::bridge::BridgeError::Internal(e.to_string())),
        };
        cx.update(|cx| done(result, cx));
    })
    .detach();
}

/// List simulators and devices again, then refresh the device in view.
pub fn refresh_catalog(cx: &mut App) {
    spawn(
        cx,
        |bridge| bridge.device_catalog(),
        |result, cx| {
            let Ok(catalog) = result else { return };
            let device = common::update_store(cx, false, |s, _| {
                s.device_catalog = Some(catalog);
                s.filters.device.clone()
            });
            if let Some(device) = device {
                refresh_device(device, cx);
            }
        },
    );
}

/// Read installed apps and saved media for `device_id` when its driver knows it.
pub fn refresh_device(device_id: String, cx: &mut App) {
    let (booted, lists_apps) = {
        let store = store(cx);
        let s = store.read(cx);
        let Some(device) = s.device_catalog.as_ref().and_then(|c| c.device(&device_id)) else {
            return;
        };
        (
            device.state.is_booted(),
            device.supports(Capability::ListApps),
        )
    };
    if booted && lists_apps {
        let id = device_id.clone();
        spawn(cx, move |bridge| bridge.device_apps(id), {
            let id = device_id.clone();
            move |result, cx| {
                if let Ok(apps) = result {
                    common::update_store(cx, true, |s, _| {
                        s.device_installed_apps.insert(id, apps);
                    });
                }
            }
        });
    }
    refresh_media(device_id, cx);
}

fn refresh_media(device_id: String, cx: &mut App) {
    let id = device_id.clone();
    spawn(
        cx,
        move |bridge| bridge.device_media(Some(id), MEDIA_LIMIT),
        move |result, cx| {
            if let Ok(media) = result {
                common::update_store(cx, false, |s, _| {
                    s.device_media.insert(device_id, media);
                });
            }
        },
    );
}

/// Run `action` on `device_id` unless another action is still running there.
pub fn perform(device_id: String, action: DeviceAction, cx: &mut App) {
    let started = common::update_store(cx, false, |s, _| {
        if s.device_action_running.contains_key(&device_id) {
            return false;
        }
        s.device_action_running
            .insert(device_id.clone(), action.label());
        true
    });
    if !started {
        return;
    }
    let refresh_list = matches!(
        action,
        DeviceAction::Boot
            | DeviceAction::Shutdown
            | DeviceAction::StartRecording
            | DeviceAction::StopRecording
    );
    let id = device_id.clone();
    // Booting or stopping a recording can take a minute; it gets its own thread.
    spawn_long(
        cx,
        move |bridge| bridge.device_perform(id, action),
        move |result, cx| {
            let saved_file = matches!(&result, Ok(outcome) if outcome.file.is_some());
            let message = match result {
                Ok(outcome) => outcome.message,
                Err(error) => super::plain_words::plain_error(&error.to_string()),
            };
            common::update_store(cx, true, |s, _| {
                s.device_action_running.remove(&device_id);
                s.push_toast(Toast::new(message), None);
            });
            if refresh_list {
                refresh_catalog(cx);
            } else if saved_file {
                refresh_media(device_id, cx);
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_jobs_run_on_their_own_named_thread_and_report_panics() {
        let rx = run_on_own_thread("sg-test-job", || {
            std::thread::current().name().map(str::to_string)
        })
        .unwrap();
        let name = rx.recv().unwrap().unwrap();
        assert_eq!(name.as_deref(), Some("sg-test-job"));
        let rx = run_on_own_thread("sg-test-job", || -> u8 { panic!("boom") }).unwrap();
        assert!(rx.recv().unwrap().is_err());
    }
}
