//! Shared workbench helpers: icon/label primitives styled from the Streamglass tokens and the
//! engine commands every workbench view calls (capture/proxy toggles, delete with undo, pin,
//! exports, cURL copy, TLS allowlist, clear captures, routes).
//!
//! Commands mutate the shared [`AppStore`] and run blocking [`crate::UiBackendBridge`] calls on
//! the background executor (bridge threading contract). Validation stays in the engine.

use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::{App, AppContext as _, ClipboardItem, Context, Window};

use crate::bridge::{BridgeError, ExportKind, Toast, ToolId, UtilityWindowRoute};
use crate::overlays::{ConfirmRequest, confirm};
use crate::state::{AppStore, CaptureStatus, StoreEvent, is_tunnel};

// ---------------------------------------------------------------------------
// Visual primitives
// ---------------------------------------------------------------------------

// The shared building blocks live in `crate::components`; every workbench view keeps importing
// them from here so the call sites stay stable and identical to the other windows.
pub(crate) use crate::components::hover_button::HoverExpandTracker;
pub(crate) use crate::components::{TooltipText, icon, menu_shadow, mono_font};

// ---------------------------------------------------------------------------
// Store access
// ---------------------------------------------------------------------------

/// Mutate the shared store, then emit `Changed` (+ `MenuStateChanged` when `menus`) and notify.
pub(crate) fn update_store<R>(
    cx: &mut App,
    menus: bool,
    f: impl FnOnce(&mut AppStore, &mut Context<AppStore>) -> R,
) -> R {
    let store = crate::store(cx);
    store.update(cx, |store, cx| {
        let result = f(store, cx);
        cx.emit(StoreEvent::Changed);
        if menus {
            cx.emit(StoreEvent::MenuStateChanged);
        }
        cx.notify();
        result
    })
}

fn report_error(error: BridgeError, cx: &mut App) {
    let message = error.to_string();
    update_store(cx, true, |store, _| {
        store.busy = false;
        store.action_error = Some(message.clone());
        store.push_toast(Toast::new(message), None);
    });
}

/// Run a blocking bridge call off the main thread, then apply the result on the foreground.
pub(crate) fn bridge_task<T: Send + 'static>(
    cx: &mut App,
    op: impl FnOnce(crate::SharedBridge) -> crate::BridgeResult<T> + Send + 'static,
    done: impl FnOnce(T, &mut App) + 'static,
) {
    let bridge = crate::bridge(cx);
    cx.spawn(async move |cx| {
        let result = cx.background_spawn(async move { op(bridge) }).await;
        cx.update(|cx| match result {
            Ok(value) => done(value, cx),
            Err(error) => report_error(error, cx),
        });
    })
    .detach();
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// ⌘⇧P / capture button / status state button.
pub(crate) fn toggle_capture(cx: &mut App) {
    let store = crate::store(cx);
    let (busy, status) = {
        let s = store.read(cx);
        (s.busy, s.capture_status())
    };
    if busy || status == CaptureStatus::Disconnected {
        return;
    }
    update_store(cx, true, |s, _| s.busy = true);
    bridge_task(
        cx,
        // The engine starts a stopped proxy, otherwise pauses/resumes capture and rules.
        |bridge| bridge.toggle_capture(),
        |settings, cx| {
            update_store(cx, true, |s, _| {
                s.snapshot.settings = settings;
                s.busy = false;
                s.action_error = None;
            });
        },
    );
}

/// ⌘⇧K: stop/start the proxy listener.
pub(crate) fn toggle_proxy(cx: &mut App) {
    let store = crate::store(cx);
    let (busy, connected) = {
        let s = store.read(cx);
        (s.busy, s.connected && s.connection_error.is_none())
    };
    if busy || !connected {
        return;
    }
    update_store(cx, true, |s, _| s.busy = true);
    bridge_task(
        cx,
        |bridge| bridge.toggle_proxy(),
        |settings, cx| {
            update_store(cx, true, |s, _| {
                s.snapshot.settings = settings;
                s.busy = false;
            });
        },
    );
}

/// Commit rows whose undo window closed.
pub(crate) fn commit_delete(ids: Vec<String>, cx: &mut App) {
    if ids.is_empty() {
        return;
    }
    bridge_task(cx, move |bridge| bridge.delete_records(ids), |_, _| {});
}

/// Delete with a 5s Undo toast; rows hide immediately, the engine delete runs on commit.
pub(crate) fn request_delete(ids: Vec<String>, cx: &mut App) {
    if ids.is_empty() {
        return;
    }
    let flushed = update_store(cx, true, |s, _| s.request_delete(ids));
    if let Some(flushed) = flushed {
        commit_delete(flushed, cx);
    }
}

pub(crate) fn undo_delete(cx: &mut App) -> bool {
    update_store(cx, true, |s, _| s.undo_delete())
}

/// Toast ticker: expire unheld toasts; a closed undo window commits its delete.
pub(crate) fn tick_toasts(cx: &mut App) {
    let store = crate::store(cx);
    if store.read(cx).toasts.is_empty() {
        return;
    }
    let commit = store.update(cx, |s, cx| {
        let before = s.toasts.len();
        let commit = s.expire_toasts(Instant::now());
        if s.toasts.len() != before {
            cx.emit(StoreEvent::Changed);
            cx.notify();
        }
        commit
    });
    if let Some(ids) = commit {
        commit_delete(ids, cx);
    }
}

/// Pin or unpin rows (optimistic, then the engine confirms through `StateUpdated`).
pub(crate) fn set_pinned(ids: Vec<String>, pinned: bool, cx: &mut App) {
    if ids.is_empty() {
        return;
    }
    update_store(cx, false, |s, _| {
        s.set_rows_pinned(&ids, pinned);
    });
    bridge_task(
        cx,
        move |bridge| {
            ids.into_iter()
                .try_for_each(|id| bridge.pin_record(id, pinned))
        },
        |_, _| {},
    );
}

/// Bulk "Pin": pin every target unless all are pinned already (then unpin).
pub(crate) fn bulk_pin_target(pinned: &[bool]) -> bool {
    !pinned.iter().all(|p| *p)
}

/// Write text to the clipboard and show a toast ("Copied…" uses the check icon).
pub(crate) fn copy_text(text: String, toast: &str, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    let toast = toast.to_string();
    update_store(cx, false, |s, _| {
        s.push_toast(Toast::new(toast), None);
    });
}

/// Whether ⌘C / "Export cURL" may run for this row (`copySelectedCurl`): a decrypted request
/// with no native text selection taking precedence.
pub(crate) fn can_copy_curl(row: Option<&streamglass_core::StateRow>, text_selected: bool) -> bool {
    !text_selected && row.is_some_and(|r| !is_tunnel(r) && r.is_encrypted != Some(true))
}

/// ⌘C: copy the engine's cURL command for the focused row.
pub(crate) fn copy_curl(id: String, cx: &mut App) {
    bridge_task(
        cx,
        move |bridge| bridge.curl_command(id),
        |text, cx| copy_text(text, "Copied cURL command", cx),
    );
}

fn downloads_dir(cx: &App) -> PathBuf {
    std::env::var_os("HOME")
        .map(|home| PathBuf::from(home).join("Downloads"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| crate::bridge(cx).data_dir())
}

fn save_payload(payload: crate::bridge::ExportPayload, cx: &mut App) {
    let dir = downloads_dir(cx);
    let path = cx.prompt_for_new_path(&dir, Some(&payload.suggested_name));
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(path))) = path.await else {
            return;
        };
        let written = cx
            .background_spawn(async move { std::fs::write(&path, &payload.bytes) })
            .await;
        if let Err(error) = written {
            cx.update(|cx| report_error(BridgeError::Io(error.to_string()), cx));
        }
    })
    .detach();
}

/// Context menu / File ▸ Export Selected.
pub(crate) fn export_record(id: String, kind: ExportKind, cx: &mut App) {
    bridge_task(
        cx,
        move |bridge| bridge.export_record(id, kind),
        save_payload,
    );
}

/// Toolbar "Export" (all captures).
pub(crate) fn export_all(cx: &mut App) {
    bridge_task(cx, |bridge| bridge.export_all(), save_payload);
}

/// Drop `.sgrules` / `.json` files onto the main workbench: import them into the engine, refresh
/// the snapshot, and open destination Breakpoint/Script windows with confirmation banners.
pub(crate) fn import_rule_paths(paths: Vec<PathBuf>, cx: &mut App) {
    bridge_task(
        cx,
        move |bridge| {
            let bundles =
                crate::editors::read_rule_bundle_files(&paths).map_err(BridgeError::Validation)?;
            let summary = bridge.rules_import(bundles)?;
            let snapshot = bridge.snapshot()?;
            Ok((summary, snapshot))
        },
        |(summary, snapshot), cx| {
            crate::store(cx).update(cx, |store, cx| {
                let events =
                    store.apply_event(crate::bridge::UiEvent::StateUpdated(Box::new(snapshot)));
                for event in events {
                    cx.emit(event);
                }
                for route in store.report_rule_import(&summary, None) {
                    cx.emit(StoreEvent::RouteRequested(route));
                }
                store.busy = false;
                store.action_error = None;
                cx.notify();
            });
        },
    );
}

/// Bulk "Export": every target, one save prompt each (engine formats a request export).
pub(crate) fn export_many(ids: Vec<String>, cx: &mut App) {
    for id in ids {
        export_record(id, ExportKind::Request, cx);
    }
}

/// Toolbar "Clear" / Capture ▸ Clear: confirm, then delete everything (or one device's records).
///
/// Uses the same Electron-matched centered danger dialog as every other destructive action
/// (`overlays::confirm`): Cancel / Delete buttons, Esc and backdrop click cancel, Enter confirms.
pub(crate) fn confirm_clear_captures(device: Option<String>, _window: &mut Window, cx: &mut App) {
    let title = match &device {
        Some(id) => format!(
            "Delete all captures for {}?",
            crate::store(cx).read(cx).device_display_name(id)
        ),
        None => "Delete all captured requests?".to_string(),
    };
    confirm(
        ConfirmRequest::new(title, "Delete")
            .message("This cannot be undone.")
            .danger(),
        move |ok, _, cx| {
            if !ok {
                return;
            }
            bridge_task(
                cx,
                move |bridge| bridge.clear_captures(device),
                |_, cx| {
                    update_store(cx, true, |s, _| {
                        s.selection = Default::default();
                        s.detail = None;
                    });
                },
            );
        },
        cx,
    );
}

/// Host menu / context menu: add the host to the TLS allowlist through the engine.
pub(crate) fn enable_tls_inspection(host: String, cx: &mut App) {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() {
        return;
    }
    let mut domains = crate::store(cx)
        .read(cx)
        .snapshot
        .settings
        .settings
        .tls_domains
        .clone();
    if domains.iter().any(|d| d.eq_ignore_ascii_case(&host)) {
        return;
    }
    domains.push(host.clone());
    update_store(cx, true, |s, _| s.busy = true);
    bridge_task(
        cx,
        move |bridge| {
            bridge.settings_update(streamglass_core::SettingsUpdate {
                tls_domains: Some(domains),
                ..Default::default()
            })
        },
        move |settings, cx| {
            update_store(cx, true, |s, _| {
                s.snapshot.settings = settings;
                s.busy = false;
                s.push_toast(
                    Toast::new(format!("SSL inspection enabled for {host}")),
                    None,
                );
            });
        },
    );
}

/// Whether a host is on the TLS allowlist (exact or `*.suffix` wildcard).
pub(crate) fn host_inspected(domains: &[String], host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    domains.iter().any(|d| {
        let d = d.trim().to_ascii_lowercase();
        match d.strip_prefix("*.") {
            Some(suffix) => host == suffix || host.ends_with(&format!(".{suffix}")),
            None => host == d,
        }
    })
}

pub(crate) fn route(route: UtilityWindowRoute, cx: &mut App) {
    crate::request_route(route, cx);
}

pub(crate) fn open_tool(tool: ToolId, record_id: Option<String>, cx: &mut App) {
    route(
        UtilityWindowRoute::Tools {
            tool: Some(tool),
            record_id,
        },
        cx,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::synthetic_row;

    #[test]
    fn curl_copy_requires_decrypted_request_and_no_text_selection() {
        let mut row = synthetic_row("a", "GET", "https://api.example.test/v1", 1.0);
        assert!(can_copy_curl(Some(&row), false));
        assert!(
            !can_copy_curl(Some(&row), true),
            "native text selection wins"
        );
        assert!(!can_copy_curl(None, false));
        row.is_encrypted = Some(true);
        assert!(!can_copy_curl(Some(&row), false));
        let mut tunnel = synthetic_row("t", "CONNECT", "api.example.test:443", 1.0);
        tunnel.kind = "tunnel".into();
        assert!(!can_copy_curl(Some(&tunnel), false));
    }

    #[test]
    fn bulk_pin_pins_unless_everything_is_pinned() {
        assert!(bulk_pin_target(&[false, true]));
        assert!(bulk_pin_target(&[false]));
        assert!(!bulk_pin_target(&[true, true]));
    }

    #[test]
    fn tls_allowlist_matches_exact_and_wildcards() {
        let domains = vec![
            "api.example.test".to_string(),
            "*.cdn.example.test".to_string(),
        ];
        assert!(host_inspected(&domains, "API.example.test"));
        assert!(host_inspected(&domains, "img.cdn.example.test"));
        assert!(host_inspected(&domains, "cdn.example.test"));
        assert!(!host_inspected(&domains, "example.test"));
    }

    #[test]
    fn hover_expand_tracker_is_the_shared_oscillation_proof_tracker() {
        let mut tracker = HoverExpandTracker::default();
        assert!(!tracker.set_hovered("a", false, None));
        assert!(tracker.set_hovered("a", true, None));
        assert!(tracker.is_hovered("a"));
        assert!(!tracker.set_hovered("a", true, None));

        // Switching to "b" collapses "a" and expands "b".
        assert!(tracker.set_hovered("b", true, None));
        assert!(!tracker.is_hovered("a"));
        assert!(tracker.is_hovered("b"));
        assert!(tracker.is_collapsing("a"));

        // Leaving "b" starts its collapse and clears the hovered button.
        assert!(tracker.set_hovered("b", false, None));
        assert!(!tracker.is_hovered("b"));
        assert!(tracker.is_collapsing("b"));
    }
}
