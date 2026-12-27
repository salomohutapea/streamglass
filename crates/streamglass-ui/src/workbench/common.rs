//! Shared workbench helpers: icon/label primitives styled from the Streamglass tokens and the
//! engine commands every workbench view calls (capture/proxy toggles, delete with undo, pin,
//! exports, cURL copy, TLS allowlist, clear captures, routes).
//!
//! Commands mutate the shared [`AppStore`] and run blocking [`crate::UiBackendBridge`] calls on
//! the background executor (bridge threading contract). Validation stays in the engine.

use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::{App, AppContext as _, ClipboardItem, Context, SharedString, Window};

use crate::bridge::{BridgeError, ExportKind, Toast, ToastIcon, ToolId, UtilityWindowRoute};
use crate::overlays::{ConfirmRequest, confirm};
use crate::state::{AppStore, CaptureStatus, StoreEvent, TableSelection, is_tunnel};

/// Drag payload carried when dragging one or more capture rows from the traffic table onto a
/// sidebar library target (`Pinned` or `Saved`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DraggedCaptures {
    pub ids: Vec<String>,
    pub label: SharedString,
}

/// Resolve which capture IDs a drag starting on `row_id` carries: the current multi-selection
/// when `row_id` is part of it, otherwise just `[row_id]`.
pub(crate) fn drag_capture_ids(
    row_id: &str,
    selection: &TableSelection,
    visible_rows: &[std::rc::Rc<streamglass_core::StateRow>],
) -> Vec<String> {
    if selection.selected_ids.len() > 1 && selection.selected_ids.contains(row_id) {
        let ordered: Vec<String> = visible_rows
            .iter()
            .filter(|row| selection.selected_ids.contains(&row.id))
            .map(|row| row.id.clone())
            .collect();
        if !ordered.is_empty() {
            return ordered;
        }
    }
    vec![row_id.to_string()]
}

/// Short label shown in the drag ghost while dragging table rows to the sidebar.
pub(crate) fn drag_capture_label(row: &streamglass_core::StateRow, count: usize) -> SharedString {
    if count > 1 {
        return SharedString::from(format!("{count} requests"));
    }
    let method = row.method.trim();
    let url_path = row
        .url
        .split_once("://")
        .and_then(|(_, rest)| rest.find('/').map(|ix| &rest[ix..]))
        .filter(|p| !p.is_empty());
    let target = url_path
        .or_else(|| row.host.as_deref().filter(|h| !h.is_empty()))
        .unwrap_or(row.url.as_str());
    let text = if method.is_empty() {
        target.to_string()
    } else {
        format!("{method} {target}")
    };
    let mut clipped = String::new();
    for (ix, ch) in text.chars().enumerate() {
        if ix >= 40 {
            clipped.push('…');
            break;
        }
        clipped.push(ch);
    }
    SharedString::from(clipped)
}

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

/// ⇧⌘P / capture button / status state button.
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
                s.snapshot.settings = std::sync::Arc::new(settings);
                s.busy = false;
                s.action_error = None;
            });
        },
    );
}

/// ⇧⌘K: stop/start the proxy listener.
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
                s.snapshot.settings = std::sync::Arc::new(settings);
                s.busy = false;
                s.action_error = None;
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

/// Context menu "Save to sidebar" / "Remove from Saved": optimistic row update, then the engine.
pub(crate) fn set_saved(ids: Vec<String>, saved: bool, cx: &mut App) {
    if ids.is_empty() {
        return;
    }
    update_store(cx, false, |s, _| {
        s.set_rows_saved(&ids, saved);
        let count = ids.len();
        let message = match (saved, count) {
            (true, 1) => "Saved to the sidebar".to_string(),
            (true, n) => format!("Saved {n} requests to the sidebar"),
            (false, 1) => "Removed from Saved".to_string(),
            (false, n) => format!("Removed {n} requests from Saved"),
        };
        s.push_toast(Toast::new(message), None);
    });
    bridge_task(
        cx,
        move |bridge| {
            ids.into_iter()
                .try_for_each(|id| bridge.set_record_saved(id, saved))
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

/// Shell environment export command for HTTP/HTTPS proxy usage (`export http_proxy=… https_proxy=…`).
pub(crate) fn proxy_shell_exports(address: &str) -> String {
    let address = address.trim();
    if address.is_empty() {
        return String::new();
    }
    format!("export http_proxy=http://{address} https_proxy=http://{address}")
}

/// Copy the proxy `host:port` address to the clipboard and show a confirmation toast.
pub(crate) fn copy_proxy_address(address: &str, cx: &mut App) {
    let address = address.trim();
    if address.is_empty() {
        return;
    }
    copy_text(address.to_string(), &format!("Copied {address}"), cx);
}

/// Copy shell proxy export commands to the clipboard and show a confirmation toast.
pub(crate) fn copy_proxy_shell_exports(address: &str, cx: &mut App) {
    let exports = proxy_shell_exports(address);
    if exports.is_empty() {
        return;
    }
    copy_text(exports, "Copied shell proxy exports", cx);
}

/// Open Settings directly on the Proxy section.
pub(crate) fn open_proxy_settings(cx: &mut App) {
    route(
        UtilityWindowRoute::Settings {
            section: Some(crate::bridge::SettingsSection::Proxy),
        },
        cx,
    );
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
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&payload.suggested_name)
            .to_string();
        let written = cx
            .background_spawn(async move { std::fs::write(&path, &payload.bytes) })
            .await;
        match written {
            Ok(()) => cx.update(|cx| {
                update_store(cx, false, |s, _| {
                    s.push_toast(
                        Toast::new(format!("Saved {filename}")).with_icon(ToastIcon::Info),
                        None,
                    );
                });
            }),
            Err(error) => cx.update(|cx| report_error(BridgeError::Io(error.to_string()), cx)),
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

/// Context menu / inspector "Export all (.zip)": every export format of the targets in one ZIP.
pub(crate) fn export_bundle(ids: Vec<String>, cx: &mut App) {
    if ids.is_empty() {
        return;
    }
    bridge_task(
        cx,
        move |bridge| bridge.export_bundle(ids, None),
        save_payload,
    );
}

/// One export format for the targets: a single file for one capture, one ZIP for several, so a
/// multi-row selection is a single save prompt.
pub(crate) fn export_targets(ids: Vec<String>, kind: ExportKind, cx: &mut App) {
    match ids.as_slice() {
        [] => {}
        [id] => export_record(id.clone(), kind, cx),
        _ => bridge_task(
            cx,
            move |bridge| bridge.export_bundle(ids, Some(kind)),
            save_payload,
        ),
    }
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

/// Toolbar "Clear" / Capture ▸ Clear: confirm, then delete everything (or one device's records).
///
/// Uses the same Electron-matched centered danger dialog as every other destructive action
/// (`overlays::confirm`): Cancel / Delete buttons, Esc and backdrop click cancel, Enter confirms.
pub(crate) fn confirm_clear_captures(device: Option<String>, _window: &mut Window, cx: &mut App) {
    let title = match &device {
        Some(id) => format!(
            "Delete captures for {}?",
            crate::store(cx).read(cx).device_display_name(id)
        ),
        None => "Delete captured requests?".to_string(),
    };
    confirm(
        ConfirmRequest::new(title, "Delete")
            .message("Pinned and saved requests are kept. This cannot be undone.")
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
                s.snapshot.settings = std::sync::Arc::new(settings);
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

    #[test]
    fn drag_capture_ids_uses_multi_selection_only_when_row_is_selected() {
        let rows = vec![
            std::rc::Rc::new(synthetic_row(
                "r1",
                "GET",
                "https://api.example.test/one",
                1.0,
            )),
            std::rc::Rc::new(synthetic_row(
                "r2",
                "POST",
                "https://api.example.test/two",
                2.0,
            )),
            std::rc::Rc::new(synthetic_row(
                "r3",
                "DELETE",
                "https://api.example.test/three",
                3.0,
            )),
        ];
        let mut selection = TableSelection::default();
        selection.selected_ids.insert("r1".into());
        selection.selected_ids.insert("r3".into());

        assert_eq!(drag_capture_ids("r1", &selection, &rows), vec!["r1", "r3"]);
        assert_eq!(drag_capture_ids("r2", &selection, &rows), vec!["r2"]);
        assert_eq!(drag_capture_label(&rows[0], 1).as_ref(), "GET /one");
        assert_eq!(drag_capture_label(&rows[0], 2).as_ref(), "2 requests");
    }

    #[test]
    fn proxy_shell_exports_formats_http_and_https_vars() {
        assert_eq!(
            proxy_shell_exports("127.0.0.1:9090"),
            "export http_proxy=http://127.0.0.1:9090 https_proxy=http://127.0.0.1:9090"
        );
        assert_eq!(proxy_shell_exports("  "), "");
    }
}
