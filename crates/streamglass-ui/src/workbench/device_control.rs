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
    spawn(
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
