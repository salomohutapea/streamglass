//! MCP approval and LAN device prompts (`SecurityPrompts.tsx` `AiApprovalPrompt` /
//! `LanDevicePrompt`, `security-prompts.css`, spec §3.J).
//!
//! One prompt at a time, oldest first; Deny is the default (Esc denies) and an unanswered MCP
//! request is auto-denied by the engine. The LAN prompt is suppressed while Settings, Connect a
//! device (which shows the request inline), the device editor, the tour or the walkthrough is
//! open (`App.tsx`). Neither prompt closes on a backdrop click.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Div, FontWeight, Global, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, div,
};
use streamglass_core::LanPendingRequest;

use super::OverlayHost;
use crate::bridge::ApprovalDecision;
use crate::state::{ActiveOverlay, AppStore, WindowRegistry};
use crate::theme::{WindowKind, metrics, typography};
use crate::windows::ui;

/// Whether the main-window LAN prompt is hidden because another surface owns the decision.
#[must_use]
pub fn lan_suppressed<H: Copy + PartialEq>(
    windows: &WindowRegistry<H>,
    overlay: &ActiveOverlay,
) -> bool {
    windows.is_open(WindowKind::Settings)
        || windows.is_open(WindowKind::ConnectDevice)
        || matches!(
            overlay,
            ActiveOverlay::CustomizeDevice { .. }
                | ActiveOverlay::Onboarding
                | ActiveOverlay::Walkthrough
        )
}

/// Waiting (not denied) LAN requests, oldest first.
#[must_use]
pub fn waiting_lan(requests: &[LanPendingRequest]) -> Vec<&LanPendingRequest> {
    let mut waiting: Vec<_> = requests.iter().filter(|r| !r.denied).collect();
    waiting.sort_by(|a, b| a.first_seen.total_cmp(&b.first_seen));
    waiting
}

/// The LAN request the main window should prompt for, if any.
#[must_use]
pub fn pending_lan(store: &AppStore) -> Option<&LanPendingRequest> {
    if store.lan_prompt_suppressed() {
        return None;
    }
    waiting_lan(&store.snapshot.lan_requests).into_iter().next()
}

/// Formats `"N connection(s) refused so far"`.
#[must_use]
pub fn refusals(count: u64) -> String {
    format!(
        "{count} connection{} refused so far",
        if count == 1 { "" } else { "s" }
    )
}

/// Seconds until an approval auto-denies.
#[must_use]
pub fn seconds_left(expires_at_ms: i64, now_ms: i64) -> i64 {
    ((expires_at_ms - now_ms) / 1000).max(0)
}

/// Escapes invisible and bidirectional control characters as `\uXXXX`.
#[must_use]
pub fn visible_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            let n = c as u32;
            let hidden = matches!(
                n,
                0x00..=0x08
                    | 0x0b..=0x1f
                    | 0x7f..=0x9f
                    | 0x061c
                    | 0x200b..=0x200f
                    | 0x202a..=0x202e
                    | 0x2060..=0x206f
                    | 0xfeff
            );
            if hidden {
                format!("\\u{n:04x}")
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Ids/addresses with a decision in flight.
#[derive(Default)]
struct PromptBusy(HashSet<String>);
impl Global for PromptBusy {}

/// Returns whether a security prompt or LAN decision is currently in flight for `key`.
#[must_use]
pub(crate) fn is_busy(key: &str, cx: &App) -> bool {
    cx.try_global::<PromptBusy>()
        .is_some_and(|b| b.0.contains(key))
}

/// Resolve an MCP approval in the engine and drop it locally on success.
pub fn decide_approval(id: String, decision: ApprovalDecision, cx: &mut App) {
    if !cx.default_global::<PromptBusy>().0.insert(id.clone()) {
        return;
    }
    let bridge = crate::bridge(cx);
    let task = cx.background_executor().spawn({
        let id = id.clone();
        async move { bridge.approve_mcp(id, decision).map_err(|e| e.to_string()) }
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            cx.default_global::<PromptBusy>().0.remove(&id);
            let store = crate::store(cx);
            store.update(cx, |s, cx| {
                match result {
                    Ok(()) => s.approvals.retain(|a| a.id != id),
                    Err(error) => s.action_error = Some(error),
                }
                cx.notify();
            });
        });
    })
    .detach();
}

/// Allow or deny a LAN device in the engine and update local state on success.
pub fn decide_lan(address: String, decision: ApprovalDecision, cx: &mut App) {
    if !cx.default_global::<PromptBusy>().0.insert(address.clone()) {
        return;
    }
    let bridge = crate::bridge(cx);
    let task = cx.background_executor().spawn({
        let address = address.clone();
        async move {
            bridge
                .approve_lan(address, decision)
                .map_err(|e| e.to_string())
        }
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            cx.default_global::<PromptBusy>().0.remove(&address);
            let store = crate::store(cx);
            store.update(cx, |s, cx| {
                match result {
                    Ok(()) if decision == ApprovalDecision::Allow => {
                        s.snapshot.lan_requests.retain(|r| r.address != address);
                    }
                    Ok(()) => {
                        for req in &mut s.snapshot.lan_requests {
                            if req.address == address {
                                req.denied = true;
                            }
                        }
                    }
                    Err(error) => s.action_error = Some(error),
                }
                cx.notify();
            });
        });
    })
    .detach();
}

impl OverlayHost {
    /// Shared prompt frame: dim backdrop (no dismissal), focus, Esc -> `on_escape`.
    fn prompt_frame(
        &self,
        dialog: Div,
        on_escape: impl Fn(&mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .absolute()
            .inset_0()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    on_escape(cx);
                    cx.stop_propagation();
                }
            }))
            .child(self.present_dialog(dialog, None, |_, _, _| {}, cx))
            .into_any_element()
    }

    fn prompt_head(glyph: IconName, kind: &str, title: &str, cx: &App) -> Div {
        let p = ui::palette(cx);
        div()
            .flex()
            .gap(px(12.0))
            .items_start()
            // `.approval-head`: 16px 18px with a hairline under it.
            .px(px(18.0))
            .py(px(16.0))
            .border_b_1()
            .border_color(p.line.to_hsla())
            .child(
                div()
                    .size(px(34.0))
                    .flex_none()
                    .rounded(px(8.0))
                    .bg(p.q_warn.mix(p.bg, 14.0).to_hsla())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(ui::icon(glyph, 18.0, p.q_warn)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .min_w(px(0.0))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(p.q_warn.to_hsla())
                            .child(SharedString::from(kind.to_uppercase())),
                    )
                    .child(
                        div()
                            .text_size(px(typography::H2))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(visible_text(title))),
                    ),
            )
    }

    fn prompt_foot(status: String, deny: Button, allow: Button, cx: &App) -> Div {
        let p = ui::palette(cx);
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(p.line.to_hsla())
            .bg(p.sidebar.to_hsla())
            .child(div().flex_1().child(ui::muted(status, &p)))
            .child(deny)
            .child(allow)
    }

    pub(super) fn render_approval(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (current, waiting) = {
            let s = crate::store(cx).read(cx);
            (s.approvals.first().cloned()?, s.approvals.len() - 1)
        };
        let p = ui::palette(cx);
        let mono = ui::mono(cx);
        let busy = is_busy(&current.id, cx);
        let (deny_id, allow_id, esc_id) =
            (current.id.clone(), current.id.clone(), current.id.clone());
        // `.approval-detail li`: `--raised` cards (5px radius, 7px 10px, 11px); multiline values
        // are code that scrolls after 180px.
        let details =
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .children(
                    current
                        .details
                        .iter()
                        .enumerate()
                        .map(|(index, (label, value))| {
                            let multiline = value.contains('\n');
                            let value_el = div()
                                .id(SharedString::from(format!(
                                    "approval-detail-{}-{index}",
                                    current.id
                                )))
                                .min_w(px(0.0))
                                .flex_1()
                                .child(SharedString::from(visible_text(value)));
                            div()
                                .flex()
                                .gap(px(8.0))
                                .px(px(10.0))
                                .py(px(7.0))
                                .rounded(px(5.0))
                                .bg(p.raised.to_hsla())
                                .text_size(px(11.0))
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(p.muted.to_hsla())
                                        .child(SharedString::from(visible_text(label))),
                                )
                                .child(if multiline {
                                    value_el
                                        .font_family(mono.clone())
                                        .text_size(px(10.0))
                                        .whitespace_normal()
                                        .max_h(px(180.0))
                                        .overflow_y_scroll()
                                } else {
                                    value_el
                                })
                        }),
                );
        let body = div()
            .id(SharedString::from(format!("approval-body-{}", current.id)))
            .flex()
            .flex_col()
            .gap(px(10.0))
            // `.approval-body`: 16px 18px, scrolls past 55vh.
            .px(px(18.0))
            .pt(px(16.0))
            .pb(px(16.0))
            .max_h(window.viewport_size().height * 0.55)
            .overflow_y_scroll()
            .child(ui::callout(
                "Your AI assistant (MCP client) asked for this. Allow only if you did.",
                p.q_warn,
                &p,
            ))
            .child(details)
            .when_some(current.source.clone(), |d, source| {
                d.child(
                    div()
                        .id(SharedString::from(format!(
                            "approval-source-{}",
                            current.id
                        )))
                        .max_h(px(180.0))
                        .overflow_y_scroll()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(p.raised.to_hsla())
                        .font_family(mono.clone())
                        .text_size(px(11.0))
                        .child(SharedString::from(visible_text(&source))),
                )
            })
            .when(waiting > 0, |d| {
                d.child(ui::muted(format!("+{waiting} waiting"), &p))
            });
        let foot = Self::prompt_foot(
            format!(
                "Auto-deny in {}s",
                seconds_left(current.expires_at_ms, now_ms())
            ),
            Button::new("approval-deny")
                .px(px(14.0))
                .label("Deny")
                .disabled(busy)
                .when(!busy, |b| b.cursor_pointer())
                .on_click(move |_, _, cx| {
                    decide_approval(deny_id.clone(), ApprovalDecision::Deny, cx)
                }),
            Button::new("approval-allow")
                .px(px(14.0))
                .primary()
                .label("Allow")
                .disabled(busy)
                .when(!busy, |b| b.cursor_pointer())
                .on_click(move |_, _, cx| {
                    decide_approval(allow_id.clone(), ApprovalDecision::Allow, cx)
                }),
            cx,
        );
        let dialog = Self::dialog(metrics::APPROVAL_WIDTH, window, cx)
            .child(Self::prompt_head(
                IconName::Bot,
                current.kind.label(),
                &current.title,
                cx,
            ))
            .child(body)
            .child(foot);
        Some(self.prompt_frame(
            dialog,
            move |cx| decide_approval(esc_id.clone(), ApprovalDecision::Deny, cx),
            cx,
        ))
    }

    pub(super) fn render_lan_prompt(
        &mut self,
        req: LanPendingRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (name, waiting, expiry) = {
            let s = crate::store(cx).read(cx);
            (
                s.device_names
                    .get(&req.address)
                    .filter(|n| **n != req.address)
                    .cloned(),
                waiting_lan(&s.snapshot.lan_requests)
                    .len()
                    .saturating_sub(1),
                s.snapshot.lan_device_ttl_seconds > 0,
            )
        };
        let p = ui::palette(cx);
        let busy = is_busy(&req.address, cx);
        let (deny_addr, allow_addr, esc_addr) = (
            req.address.clone(),
            req.address.clone(),
            req.address.clone(),
        );
        let device = ui::card(&p)
            .bg(p.raised.to_hsla())
            .gap(px(2.0))
            .child(
                div()
                    .font_family(ui::mono(cx))
                    .text_size(px(15.0))
                    .font_weight(FontWeight::BOLD)
                    .child(SharedString::from(req.address.clone())),
            )
            .children(name.map(|n| {
                div().text_size(px(12.0)).child(SharedString::from(format!(
                    "Unverified network name: {}",
                    visible_text(&n)
                )))
            }))
            .child(ui::muted(refusals(req.attempts), &p));
        let expiry_note = if expiry {
            " An approval lasts 24 hours."
        } else {
            ""
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .px(px(18.0))
            .pt(px(16.0))
            .pb(px(16.0))
            .text_size(px(12.0))
            .child(device)
            .child(ui::callout(
                "Confirm the IP address on your own test device before allowing it. \
                 Network names can be misleading.",
                p.q_warn,
                &p,
            ))
            // `.approval-body > p`: 11px `--muted`.
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(p.muted.to_hsla())
                    .child(SharedString::from(format!(
                        "Denied devices stay refused until you allow them in \
                         Settings → Proxy.{expiry_note}"
                    ))),
            )
            .when(waiting > 0, |d| {
                d.child(ui::muted(format!("+{waiting} waiting"), &p))
            });
        let foot = Self::prompt_foot(
            "Refused until you decide".into(),
            Button::new("lan-deny")
                .px(px(14.0))
                .label("Deny")
                .disabled(busy)
                .when(!busy, |b| b.cursor_pointer())
                .on_click(move |_, _, cx| {
                    decide_lan(deny_addr.clone(), ApprovalDecision::Deny, cx)
                }),
            Button::new("lan-allow")
                .px(px(14.0))
                .primary()
                .label("Allow device")
                .disabled(busy)
                .when(!busy, |b| b.cursor_pointer())
                .on_click(move |_, _, cx| {
                    decide_lan(allow_addr.clone(), ApprovalDecision::Allow, cx)
                }),
            cx,
        );
        let dialog = Self::dialog(metrics::LAN_PROMPT_WIDTH, window, cx)
            .child(Self::prompt_head(
                IconName::Smartphone,
                "New device",
                "A device wants to use this proxy",
                cx,
            ))
            .child(body)
            .child(foot);
        self.prompt_frame(
            dialog,
            move |cx| decide_lan(esc_addr.clone(), ApprovalDecision::Deny, cx),
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::WindowKey;

    fn lan(address: &str, first_seen: f64, denied: bool) -> LanPendingRequest {
        LanPendingRequest {
            address: address.into(),
            first_seen,
            last_seen: first_seen,
            attempts: 1,
            denied,
        }
    }

    #[test]
    fn pending_lan_is_oldest_waiting_request() {
        let mut store = AppStore::default();
        assert!(pending_lan(&store).is_none());
        store.snapshot.lan_requests = vec![
            lan("192.0.2.9", 30.0, false),
            lan("192.0.2.1", 10.0, true),
            lan("192.0.2.5", 20.0, false),
        ];
        assert_eq!(pending_lan(&store).unwrap().address, "192.0.2.5");
        store.overlay = ActiveOverlay::Walkthrough;
        assert!(
            pending_lan(&store).is_none(),
            "suppressed during walkthrough"
        );
        store.overlay = ActiveOverlay::Onboarding;
        assert!(pending_lan(&store).is_none(), "suppressed during tour");
        store.overlay = ActiveOverlay::CustomizeDevice {
            device_id: "x".into(),
        };
        assert!(pending_lan(&store).is_none(), "suppressed in device editor");
        store.overlay = ActiveOverlay::CommandPalette;
        assert!(pending_lan(&store).is_some());
    }

    #[test]
    fn settings_and_connect_device_windows_suppress_lan_prompt() {
        let none = ActiveOverlay::None;
        let mut windows: WindowRegistry<u32> = WindowRegistry::default();
        windows.register(WindowKey::Tools, 1);
        assert!(!lan_suppressed(&windows, &none));
        windows.register(WindowKey::Settings, 2);
        assert!(lan_suppressed(&windows, &none));
        windows.unregister(2);
        windows.register(WindowKey::ConnectDevice, 3);
        assert!(lan_suppressed(&windows, &none));
        windows.unregister(3);
        assert!(!lan_suppressed(&windows, &none));
    }

    #[test]
    fn copy_helpers() {
        assert_eq!(refusals(1), "1 connection refused so far");
        assert_eq!(refusals(3), "3 connections refused so far");
        assert_eq!(seconds_left(10_500, 1_000), 9);
        assert_eq!(seconds_left(0, 1_000), 0);
        assert_eq!(visible_text("a\u{202e}b\nc"), "a\\u202eb\nc");
    }
}
