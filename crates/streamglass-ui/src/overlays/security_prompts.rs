//! MCP approval and LAN device prompts (`SecurityPrompts.tsx` `AiApprovalPrompt` /
//! `LanDevicePrompt`, `security-prompts.css`, spec §3.J).
//!
//! One prompt at a time, oldest first; Deny is the default (Esc denies) and an unanswered MCP
//! request is auto-denied by the engine. The LAN prompt is suppressed while Settings, Connect a
//! device (which shows the request inline), the device editor, the tour or the walkthrough is
//! open (`App.tsx`). Neither prompt closes on a backdrop click.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::base::{FocusTrapElement as _, FocusableExt as _};
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::Button;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, FontWeight, Global, InteractiveElement as _,
    IntoElement, KeyDownEvent, KeyboardButton, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, div,
};
use streamglass_core::LanPendingRequest;

use super::OverlayHost;
use crate::bridge::{ApprovalDecision, ApprovalRequest};
use crate::components::focus_ring_shadow;
use crate::state::{
    ActiveOverlay, AppStore, ClosingSecurityPromptKind, StoreEvent, WindowRegistry,
};
use crate::theme::{WindowKind, metrics, radii, space, typography};
use crate::windows::ui;

/// Inert cooldown on Allow and Deny whenever a new prompt appears, preventing accidental
/// double-clicks from acting on the next queued request.
pub const PROMPT_GUARD_MS: u64 = 500;

/// Tracks when the currently displayed prompt first appeared so both UI and action handlers
/// keep Allow and Deny inert for [`PROMPT_GUARD_MS`].
#[derive(Debug, Default)]
pub struct PromptGuard {
    key: Option<String>,
    shown_at: Option<Instant>,
}

impl Global for PromptGuard {}

impl PromptGuard {
    /// Observe the currently displayed prompt key. Returns remaining cooldown when a new prompt
    /// appears or is still inside its inert window.
    pub fn observe(&mut self, key: Option<&str>, now: Instant) -> Option<Duration> {
        let guard = Duration::from_millis(PROMPT_GUARD_MS);
        match key {
            None => {
                self.key = None;
                self.shown_at = None;
                None
            }
            Some(k) => {
                if self.key.as_deref() != Some(k) {
                    self.key = Some(k.to_string());
                    self.shown_at = Some(now);
                    return Some(guard);
                }
                let shown = self.shown_at.unwrap_or(now);
                let elapsed = now.saturating_duration_since(shown);
                if elapsed >= guard {
                    None
                } else {
                    Some(guard - elapsed)
                }
            }
        }
    }

    /// Returns whether an action for `key` is permitted at `now`. Keys not currently displayed
    /// in the main-window modal (for example inline controls in Connect a device) are allowed.
    #[must_use]
    pub fn can_decide(&self, key: &str, now: Instant) -> bool {
        if self.key.as_deref() != Some(key) {
            return true;
        }
        let Some(shown) = self.shown_at else {
            return true;
        };
        now.saturating_duration_since(shown) >= Duration::from_millis(PROMPT_GUARD_MS)
    }
}

pub(crate) fn approval_guard_key(id: &str) -> String {
    format!("approval:{id}")
}

pub(crate) fn lan_guard_key(address: &str) -> String {
    format!("lan:{address}")
}

/// Update the global prompt guard for the currently displayed modal key and return remaining wait.
pub(crate) fn observe_prompt_guard(key: Option<&str>, cx: &mut App) -> Option<Duration> {
    cx.default_global::<PromptGuard>()
        .observe(key, Instant::now())
}

/// Returns whether the displayed prompt key is still inside its 500ms inert window.
#[must_use]
pub(crate) fn is_cooling_down(key: &str, cx: &App) -> bool {
    cx.try_global::<PromptGuard>()
        .is_some_and(|g| !g.can_decide(key, Instant::now()))
}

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

/// Whether `req` was dismissed with Esc and has not had a newer connection attempt since.
#[must_use]
pub fn is_lan_dismissed(req: &LanPendingRequest, dismissed: &HashMap<String, (u64, f64)>) -> bool {
    dismissed
        .get(&req.address)
        .is_some_and(|&(attempts, last_seen)| {
            req.attempts <= attempts && req.last_seen <= last_seen
        })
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
    waiting_lan(&store.snapshot.lan_requests)
        .into_iter()
        .find(|req| !is_lan_dismissed(req, &store.dismissed_lan))
}

/// Formats `"N connection(s) refused so far"`.
#[must_use]
pub fn refusals(count: u64) -> String {
    format!(
        "{count} connection{} refused so far",
        if count == 1 { "" } else { "s" }
    )
}

/// Seconds until an approval auto-denies, rounded up so `"0:00"` appears only when expired.
#[must_use]
pub fn seconds_left(expires_at_ms: i64, now_ms: i64) -> i64 {
    let remaining = expires_at_ms - now_ms;
    if remaining <= 0 {
        0
    } else {
        (remaining + 999) / 1000
    }
}

/// Format a countdown in `M:SS` form (e.g. `119 -> "1:59"`, `9 -> "0:09"`).
#[must_use]
pub fn format_countdown(seconds: i64) -> String {
    let s = seconds.max(0);
    format!("{}:{:02}", s / 60, s % 60)
}

/// Whether an approval that vanished from the pending list should show an expiration toast.
#[must_use]
pub fn should_toast_expired(locally_decided: bool, expires_at_ms: i64, now_ms: i64) -> bool {
    !locally_decided && expires_at_ms <= now_ms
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

/// Like [`visible_text`], but also escapes line breaks, tabs and line/paragraph separators so
/// the text stays on one line. Used for titles and detail labels, which are never multi-line.
#[must_use]
pub fn visible_line(text: &str) -> String {
    visible_text(text)
        .chars()
        .map(|c| match c {
            '\n' => "\\n".to_string(),
            '\t' => "\\t".to_string(),
            '\u{2028}' => "\\u2028".to_string(),
            '\u{2029}' => "\\u2029".to_string(),
            c => c.to_string(),
        })
        .collect()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Grace period after auto-activating Streamglass for a newly arrived MCP approval during which
/// keyboard activation (Enter or Space) of Allow is ignored so stray keystrokes typed in another
/// app cannot accidentally approve the request. Mouse clicks and Deny/Esc remain immediate.
pub const AUTO_ACTIVATION_KEY_GUARD: Duration = Duration::from_secs(1);

/// Tracks the post-auto-activation grace window for keyboard Allow confirmation.
#[derive(Debug, Default, Clone)]
pub struct AutoActivationKeyGuard {
    guarded_until: Option<Instant>,
}

impl AutoActivationKeyGuard {
    /// Arm (or extend) the keyboard Allow grace period from `now`.
    pub fn arm(&mut self, now: Instant) {
        let until = now + AUTO_ACTIVATION_KEY_GUARD;
        self.guarded_until = Some(match self.guarded_until {
            Some(existing) if existing > until => existing,
            _ => until,
        });
    }

    /// Returns `true` while `now` is still inside the grace period.
    #[must_use]
    pub fn is_active(&self, now: Instant) -> bool {
        self.guarded_until.is_some_and(|until| now < until)
    }

    /// Clear any active grace period (for example when no approvals remain).
    pub fn clear(&mut self) {
        self.guarded_until = None;
    }

    /// Returns `true` if `event` on an Allow button should be ignored at `now`.
    ///
    /// Enter never activates Allow on a security prompt. Space is also ignored while the
    /// auto-activation grace period is active. Pointer clicks are never blocked.
    #[must_use]
    pub fn should_ignore_allow_click(&self, event: &ClickEvent, now: Instant) -> bool {
        match event {
            ClickEvent::Keyboard(k) => match k.button {
                KeyboardButton::Enter => true,
                KeyboardButton::Space => self.is_active(now),
            },
            ClickEvent::Mouse(_) | ClickEvent::Touch(_) => false,
        }
    }

    /// Returns `true` if a raw key-down on a focused Allow button should be swallowed at `now`.
    #[must_use]
    pub fn should_block_allow_key(&self, key: &str, modified: bool, now: Instant) -> bool {
        if modified {
            return false;
        }
        match key {
            "enter" => true,
            "space" | " " => self.is_active(now),
            _ => false,
        }
    }
}

#[derive(Default)]
struct GlobalAutoActivationKeyGuard(AutoActivationKeyGuard);
impl Global for GlobalAutoActivationKeyGuard {}

/// Arm the post-auto-activation keyboard Allow guard when a new MCP approval raises the window.
pub(crate) fn arm_auto_activation_guard(cx: &mut App) {
    cx.default_global::<GlobalAutoActivationKeyGuard>()
        .0
        .arm(Instant::now());
}

/// Clear the post-auto-activation keyboard Allow guard once no MCP approvals remain.
pub(crate) fn clear_auto_activation_guard(cx: &mut App) {
    if cx.has_global::<GlobalAutoActivationKeyGuard>() {
        cx.global_mut::<GlobalAutoActivationKeyGuard>().0.clear();
    }
}

fn should_ignore_allow_click(event: &ClickEvent, cx: &App) -> bool {
    let now = Instant::now();
    cx.try_global::<GlobalAutoActivationKeyGuard>()
        .map(|g| g.0.should_ignore_allow_click(event, now))
        .unwrap_or_else(|| AutoActivationKeyGuard::default().should_ignore_allow_click(event, now))
}

fn should_block_allow_key(key: &str, modified: bool, cx: &App) -> bool {
    let now = Instant::now();
    cx.try_global::<GlobalAutoActivationKeyGuard>()
        .map(|g| g.0.should_block_allow_key(key, modified, now))
        .unwrap_or_else(|| {
            AutoActivationKeyGuard::default().should_block_allow_key(key, modified, now)
        })
}

/// Ids/addresses with a decision in flight, storing which button was pressed.
#[derive(Default)]
struct PromptBusy(HashMap<String, ApprovalDecision>);
impl Global for PromptBusy {}

/// Approval ids decided locally in this session so expiration toasts only fire on timeouts.
#[derive(Default)]
struct LocallyDecidedApprovals(HashSet<String>);
impl Global for LocallyDecidedApprovals {}

pub(crate) fn take_locally_decided(id: &str, cx: &mut App) -> bool {
    cx.try_global::<LocallyDecidedApprovals>()
        .is_some_and(|s| s.0.contains(id))
        && cx.global_mut::<LocallyDecidedApprovals>().0.remove(id)
}

/// Returns the in-flight decision for `key`, if any.
#[must_use]
pub(crate) fn busy_decision(key: &str, cx: &App) -> Option<ApprovalDecision> {
    cx.try_global::<PromptBusy>()
        .and_then(|b| b.0.get(key).copied())
}

/// Hide a LAN device prompt until that device sends another attempt (without allowing or denying).
pub fn dismiss_lan_prompt(req: LanPendingRequest, cx: &mut App) {
    let reduce = cx.reduce_motion();
    let store = crate::store(cx);
    let closing_gen = store.update(cx, |s, cx| {
        let waiting = waiting_lan(&s.snapshot.lan_requests)
            .into_iter()
            .filter(|r| !is_lan_dismissed(r, &s.dismissed_lan))
            .count()
            .saturating_sub(1);
        let device_name = s
            .device_names
            .get(&req.address)
            .filter(|n| **n != req.address)
            .cloned();
        let expiry = s.snapshot.settings.settings.lan_device_expiry;
        s.dismiss_lan(req.address.clone(), req.attempts, req.last_seen);
        let g = s.begin_closing_prompt(
            ClosingSecurityPromptKind::Lan {
                request: req,
                device_name,
                waiting,
                expiry,
            },
            reduce,
        );
        // The window manager watches this to raise the window again on the next attempt.
        cx.emit(StoreEvent::Changed);
        cx.notify();
        g
    });
    if let Some(closing_gen) = closing_gen {
        super::host::schedule_finish_closing_prompt(closing_gen, cx);
    }
}

/// Resolve an MCP approval in the engine and drop it locally on success.
pub fn decide_approval(id: String, decision: ApprovalDecision, cx: &mut App) {
    if is_cooling_down(&approval_guard_key(&id), cx) {
        return;
    }
    let busy = cx.default_global::<PromptBusy>();
    if busy.0.contains_key(&id) {
        return;
    }
    busy.0.insert(id.clone(), decision);
    let bridge = crate::bridge(cx);
    let task = cx.background_executor().spawn({
        let id = id.clone();
        async move { bridge.approve_mcp(id, decision).map_err(|e| e.to_string()) }
    });
    cx.spawn(async move |cx| {
        let result = task.await;
        cx.update(|cx| {
            cx.default_global::<PromptBusy>().0.remove(&id);
            let reduce = cx.reduce_motion();
            let store = crate::store(cx);
            let ok = result.is_ok();
            let (closing_gen, remaining_empty) = store.update(cx, |s, cx| {
                let mut closing_gen = None;
                match result {
                    Ok(()) => {
                        let resolved = s.approvals.iter().find(|a| a.id == id).cloned();
                        s.approvals.retain(|a| a.id != id);
                        if let Some(req) = resolved {
                            closing_gen = s.begin_closing_prompt(
                                ClosingSecurityPromptKind::Approval(req),
                                reduce,
                            );
                        }
                    }
                    Err(error) => s.action_error = Some(error),
                }
                cx.notify();
                (closing_gen, s.approvals.is_empty())
            });
            if remaining_empty {
                clear_auto_activation_guard(cx);
            }
            if ok {
                cx.default_global::<LocallyDecidedApprovals>().0.insert(id);
            }
            if let Some(closing_gen) = closing_gen {
                super::host::schedule_finish_closing_prompt(closing_gen, cx);
            }
        });
    })
    .detach();
}

/// Allow or deny a LAN device in the engine and update local state on success.
pub fn decide_lan(address: String, decision: ApprovalDecision, cx: &mut App) {
    if is_cooling_down(&lan_guard_key(&address), cx) {
        return;
    }
    let busy = cx.default_global::<PromptBusy>();
    if busy.0.contains_key(&address) {
        return;
    }
    busy.0.insert(address.clone(), decision);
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
            let reduce = cx.reduce_motion();
            let store = crate::store(cx);
            let closing_gen = store.update(cx, |s, cx| {
                let mut closing_gen = None;
                match result {
                    Ok(()) => {
                        let resolved = pending_lan(s).filter(|r| r.address == address).map(|req| {
                            ClosingSecurityPromptKind::Lan {
                                request: req.clone(),
                                device_name: s
                                    .device_names
                                    .get(&req.address)
                                    .filter(|n| **n != req.address)
                                    .cloned(),
                                waiting: waiting_lan(&s.snapshot.lan_requests)
                                    .len()
                                    .saturating_sub(1),
                                expiry: s.snapshot.settings.settings.lan_device_expiry,
                            }
                        });
                        if decision == ApprovalDecision::Allow {
                            s.snapshot.lan_requests.retain(|r| r.address != address);
                            s.dismissed_lan.remove(&address);
                        } else {
                            for req in &mut s.snapshot.lan_requests {
                                if req.address == address {
                                    req.denied = true;
                                }
                            }
                            s.dismissed_lan.remove(&address);
                        }
                        if let Some(kind) = resolved {
                            closing_gen = s.begin_closing_prompt(kind, reduce);
                        }
                    }
                    Err(error) => s.action_error = Some(error),
                }
                cx.notify();
                closing_gen
            });
            if let Some(closing_gen) = closing_gen {
                super::host::schedule_finish_closing_prompt(closing_gen, cx);
            }
        });
    })
    .detach();
}

impl OverlayHost {
    /// Shared prompt frame: dim backdrop (no dismissal), focus trap, Esc -> `on_escape`.
    fn prompt_frame(
        &self,
        dialog: Div,
        closing: bool,
        on_escape: impl Fn(&mut App) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if closing {
            return div()
                .absolute()
                .inset_0()
                .child(self.present_dialog(dialog, None, |_, _, _| {}, cx))
                .into_any_element();
        }
        let allow_focus = self.prompt_allow_focus.clone();
        div()
            .absolute()
            .inset_0()
            .track_focus(&self.focus)
            .tab_stop(false)
            .tab_group()
            .capture_key_down(cx.listener(move |_, event: &KeyDownEvent, window, cx| {
                // Never allow Enter (and Space during the post-auto-activation grace period) to
                // activate a focused Allow button on security prompts.
                if allow_focus.is_focused(window)
                    && should_block_allow_key(
                        &event.keystroke.key,
                        event.keystroke.modifiers.modified(),
                        cx,
                    )
                {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            }))
            .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    on_escape(cx);
                    cx.stop_propagation();
                }
            }))
            .child(self.present_dialog(dialog, None, |_, _, _| {}, cx))
            .focus_trap(
                SharedString::from(format!("prompt-trap-{}", self.overlay_epoch)),
                &self.focus,
            )
            .into_any_element()
    }

    fn prompt_head(glyph: IconName, kind: &str, title: &str, waiting: usize, cx: &App) -> Div {
        let p = ui::palette(cx);
        div()
            .flex()
            .gap(px(space::LG))
            .items_start()
            .px(px(space::XXL))
            .py(px(space::XL))
            .border_b_1()
            .border_color(p.line.to_hsla())
            .child(
                div()
                    .size(px(34.0))
                    .flex_none()
                    .rounded(px(radii::CALLOUT))
                    .bg(p.q_warn.mix(p.bg, 14.0).to_hsla())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(ui::icon(glyph, 16.0, p.q_warn)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .gap(px(space::XXS))
                    .min_w(px(0.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.q_warn.to_hsla())
                                    .child(SharedString::from(kind.to_uppercase())),
                            )
                            .when(waiting > 0, |d| {
                                d.child(
                                    div()
                                        .h(px(metrics::BADGE_HEIGHT))
                                        .px(px(space::SM))
                                        .rounded(px(radii::BADGE))
                                        .bg(p.raised.to_hsla())
                                        .border_1()
                                        .border_color(p.line.to_hsla())
                                        .flex()
                                        .items_center()
                                        .text_size(px(11.0))
                                        .text_color(p.muted.to_hsla())
                                        .child(SharedString::from(format!("1 of {}", waiting + 1))),
                                )
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(typography::H2))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(visible_line(title))),
                    ),
            )
    }

    /// Footer with a status line and the button pair: Deny (safe default) left, Allow right.
    /// `urgent` tints the status (final seconds of an auto-deny countdown) without resizing text.
    fn prompt_foot(status: String, urgent: bool, deny: Button, allow: Button, cx: &App) -> Div {
        let p = ui::palette(cx);
        let status = div()
            .text_size(px(typography::BASE))
            .text_color(if urgent { p.q_warn } else { p.muted }.to_hsla())
            .when(urgent, |d| d.font_weight(FontWeight::MEDIUM))
            .child(SharedString::from(status));
        div()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::XXL))
            .py(px(space::LG))
            .border_t_1()
            .border_color(p.line.to_hsla())
            .bg(p.sidebar.to_hsla())
            .child(div().flex_1().min_w(px(0.0)).truncate().child(status))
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
        Some(self.render_approval_view(&current, waiting, false, window, cx))
    }

    pub(super) fn render_closing_approval(
        &mut self,
        current: &ApprovalRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_approval_view(current, 0, true, window, cx)
    }

    fn render_approval_view(
        &mut self,
        current: &ApprovalRequest,
        waiting: usize,
        closing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let mono = ui::mono(cx);
        let guard_key = approval_guard_key(&current.id);
        let cooldown = if closing {
            false
        } else {
            if let Some(wait) = observe_prompt_guard(Some(&guard_key), cx) {
                self.schedule_guard_wake(guard_key.clone(), wait, cx);
            }
            is_cooling_down(&guard_key, cx)
        };
        let decision_in_flight = if closing {
            None
        } else {
            busy_decision(&current.id, cx)
        };
        let busy = decision_in_flight.is_some();
        let inert = busy || cooldown;
        let (deny_id, allow_id, esc_id) =
            (current.id.clone(), current.id.clone(), current.id.clone());
        // `.approval-detail li`: `--raised` cards (5px radius, 7px 10px, 11px); multiline values
        // are code that scrolls after 180px.
        let details = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(space::XS))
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
                            .gap(px(space::MD))
                            .px(px(space::LG))
                            .py(px(space::SM))
                            .rounded(px(radii::CARD))
                            .bg(p.raised.to_hsla())
                            .text_size(px(11.0))
                            .when(!label.is_empty(), |d| {
                                d.child(
                                    div()
                                        .w(px(64.0))
                                        .flex_none()
                                        .text_color(p.muted.to_hsla())
                                        .child(SharedString::from(visible_line(label))),
                                )
                            })
                            .child(if multiline {
                                value_el
                                    .font_family(mono.clone())
                                    .text_size(px(11.0))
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
            .gap(px(space::LG))
            // `.approval-body`: scrolls past 55vh.
            .px(px(space::XXL))
            .py(px(space::XL))
            .max_h(window.viewport_size().height * 0.55)
            .overflow_y_scroll()
            .child(div().flex_none().child(ui::callout(
                "Allow only if you asked your AI assistant to do this.",
                p.q_warn,
                &p,
            )))
            .child(details)
            .when_some(current.source.clone(), |d, source| {
                d.child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .gap(px(space::XS))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.muted.to_hsla())
                                .child("Details"),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "approval-source-{}",
                                    current.id
                                )))
                                .max_h(px(180.0))
                                .overflow_y_scroll()
                                .p(px(space::MD))
                                .rounded(px(radii::CARD))
                                .bg(p.raised.to_hsla())
                                .font_family(mono.clone())
                                .text_size(px(11.0))
                                .child(SharedString::from(visible_text(&source))),
                        ),
                )
            });
        let left = seconds_left(current.expires_at_ms, now_ms());
        let foot = Self::prompt_foot(
            format!("Auto-deny in {}", format_countdown(left)),
            left <= 10,
            Button::new("approval-deny")
                .px(px(14.0))
                .label(if decision_in_flight == Some(ApprovalDecision::Deny) {
                    "Sending"
                } else {
                    "Deny"
                })
                .disabled(inert)
                .focus_ring(false)
                .when(!closing, |b| {
                    b.track_focus(&self.prompt_deny_focus)
                        .focus_visible(|s| s.shadow(focus_ring_shadow(&p)))
                })
                .when(!inert && !closing, |b| b.cursor_pointer())
                .when(!closing, |b| {
                    b.on_click(move |_, _, cx| {
                        decide_approval(deny_id.clone(), ApprovalDecision::Deny, cx)
                    })
                }),
            Button::new("approval-allow")
                .px(px(14.0))
                .label(if decision_in_flight == Some(ApprovalDecision::Allow) {
                    "Sending"
                } else {
                    "Allow"
                })
                .disabled(inert)
                .focus_ring(false)
                .when(!closing, |b| {
                    b.track_focus(&self.prompt_allow_focus)
                        .focus_visible(|s| s.shadow(focus_ring_shadow(&p)))
                })
                .when(!inert && !closing, |b| b.cursor_pointer())
                .when(!closing, |b| {
                    b.on_click(move |event, _, cx| {
                        if should_ignore_allow_click(event, cx) {
                            return;
                        }
                        decide_approval(allow_id.clone(), ApprovalDecision::Allow, cx)
                    })
                }),
            cx,
        );
        let dialog = Self::dialog_card(metrics::APPROVAL_WIDTH, !closing, window, cx)
            .child(Self::prompt_head(
                IconName::Bot,
                current.kind.label(),
                &current.title,
                waiting,
                cx,
            ))
            .child(body)
            .child(foot);
        self.prompt_frame(
            dialog,
            closing,
            move |cx| decide_approval(esc_id.clone(), ApprovalDecision::Deny, cx),
            cx,
        )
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
                    .into_iter()
                    .filter(|r| !is_lan_dismissed(r, &s.dismissed_lan))
                    .count()
                    .saturating_sub(1),
                s.snapshot.settings.settings.lan_device_expiry,
            )
        };
        self.render_lan_prompt_view(&req, name, waiting, expiry, false, window, cx)
    }

    pub(super) fn render_closing_lan_prompt(
        &mut self,
        req: &LanPendingRequest,
        name: Option<String>,
        waiting: usize,
        expiry: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.render_lan_prompt_view(req, name, waiting, expiry, true, window, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_lan_prompt_view(
        &mut self,
        req: &LanPendingRequest,
        name: Option<String>,
        waiting: usize,
        expiry: bool,
        closing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        let guard_key = lan_guard_key(&req.address);
        let cooldown = if closing {
            false
        } else {
            if let Some(wait) = observe_prompt_guard(Some(&guard_key), cx) {
                self.schedule_guard_wake(guard_key.clone(), wait, cx);
            }
            is_cooling_down(&guard_key, cx)
        };
        let decision_in_flight = if closing {
            None
        } else {
            busy_decision(&req.address, cx)
        };
        let busy = decision_in_flight.is_some();
        let inert = busy || cooldown;
        let (deny_addr, allow_addr, esc_req) =
            (req.address.clone(), req.address.clone(), req.clone());
        let device = ui::card(&p)
            .bg(p.raised.to_hsla())
            .gap(px(space::XXS))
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
            " An approval lasts until you remove it in Settings → Proxy."
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .px(px(space::XXL))
            .py(px(space::XL))
            .text_size(px(typography::BASE))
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
            );
        let foot = Self::prompt_foot(
            "Refused for now · Esc hides this".into(),
            false,
            Button::new("lan-deny")
                .px(px(14.0))
                .label(if decision_in_flight == Some(ApprovalDecision::Deny) {
                    "Sending"
                } else {
                    "Deny"
                })
                .disabled(inert)
                .focus_ring(false)
                .when(!closing, |b| {
                    b.track_focus(&self.prompt_deny_focus)
                        .focus_visible(|s| s.shadow(focus_ring_shadow(&p)))
                })
                .when(!inert && !closing, |b| b.cursor_pointer())
                .when(!closing, |b| {
                    b.on_click(move |_, _, cx| {
                        decide_lan(deny_addr.clone(), ApprovalDecision::Deny, cx)
                    })
                }),
            Button::new("lan-allow")
                .px(px(14.0))
                .label(if decision_in_flight == Some(ApprovalDecision::Allow) {
                    "Sending"
                } else {
                    "Allow device"
                })
                .disabled(inert)
                .focus_ring(false)
                .when(!closing, |b| {
                    b.track_focus(&self.prompt_allow_focus)
                        .focus_visible(|s| s.shadow(focus_ring_shadow(&p)))
                })
                .when(!inert && !closing, |b| b.cursor_pointer())
                .when(!closing, |b| {
                    b.on_click(move |event, _, cx| {
                        if should_ignore_allow_click(event, cx) {
                            return;
                        }
                        decide_lan(allow_addr.clone(), ApprovalDecision::Allow, cx)
                    })
                }),
            cx,
        );
        let dialog = Self::dialog_card(metrics::LAN_PROMPT_WIDTH, !closing, window, cx)
            .child(Self::prompt_head(
                IconName::Smartphone,
                "New device",
                "A device wants to use this proxy",
                waiting,
                cx,
            ))
            .child(body)
            .child(foot);
        self.prompt_frame(
            dialog,
            closing,
            move |cx| dismiss_lan_prompt(esc_req.clone(), cx),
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
        assert_eq!(seconds_left(10_500, 1_000), 10);
        assert_eq!(seconds_left(10_000, 1_000), 9);
        assert_eq!(seconds_left(0, 1_000), 0);
        assert_eq!(format_countdown(119), "1:59");
        assert_eq!(format_countdown(9), "0:09");
        assert_eq!(format_countdown(0), "0:00");
        assert_eq!(visible_text("a\u{202e}b\nc"), "a\\u202eb\nc");
        assert_eq!(
            visible_line("a\u{202e}b\nc\td\re"),
            "a\\u202eb\\nc\\td\\u000de"
        );
        assert_eq!(visible_line("x\u{2028}y"), "x\\u2028y");
    }

    #[test]
    fn auto_activation_key_guard_blocks_space_for_grace_window_and_always_blocks_enter() {
        use gpui_kit::{KeyboardClickEvent, MouseClickEvent};

        let enter_click = ClickEvent::Keyboard(KeyboardClickEvent {
            button: KeyboardButton::Enter,
            bounds: Default::default(),
        });
        let space_click = ClickEvent::Keyboard(KeyboardClickEvent {
            button: KeyboardButton::Space,
            bounds: Default::default(),
        });
        let mouse_click = ClickEvent::Mouse(MouseClickEvent::default());

        let t0 = Instant::now();
        let mut guard = AutoActivationKeyGuard::default();

        // Before auto-activation: Enter is still blocked, Space and mouse clicks work.
        assert!(!guard.is_active(t0));
        assert!(guard.should_ignore_allow_click(&enter_click, t0));
        assert!(!guard.should_ignore_allow_click(&space_click, t0));
        assert!(!guard.should_ignore_allow_click(&mouse_click, t0));
        assert!(guard.should_block_allow_key("enter", false, t0));
        assert!(!guard.should_block_allow_key("space", false, t0));

        // Armed on auto-activation: Space and Enter are ignored for ~1 second; mouse clicks work.
        guard.arm(t0);
        assert!(guard.is_active(t0));
        assert!(guard.should_ignore_allow_click(&enter_click, t0));
        assert!(guard.should_ignore_allow_click(&space_click, t0));
        assert!(!guard.should_ignore_allow_click(&mouse_click, t0));
        assert!(guard.should_block_allow_key("enter", false, t0));
        assert!(guard.should_block_allow_key("space", false, t0));
        assert!(guard.should_block_allow_key(" ", false, t0));
        assert!(!guard.should_block_allow_key("space", true, t0));

        let mid = t0 + Duration::from_millis(500);
        assert!(guard.is_active(mid));
        assert!(guard.should_ignore_allow_click(&space_click, mid));
        assert!(guard.should_block_allow_key("space", false, mid));

        // Once the grace period expires, Space works on focused Allow, while Enter stays blocked.
        let after = t0 + AUTO_ACTIVATION_KEY_GUARD;
        assert!(!guard.is_active(after));
        assert!(guard.should_ignore_allow_click(&enter_click, after));
        assert!(!guard.should_ignore_allow_click(&space_click, after));
        assert!(!guard.should_ignore_allow_click(&mouse_click, after));
        assert!(guard.should_block_allow_key("enter", false, after));
        assert!(!guard.should_block_allow_key("space", false, after));

        // Clearing disarms an active guard immediately.
        guard.arm(t0);
        guard.clear();
        assert!(!guard.is_active(t0));
        assert!(!guard.should_ignore_allow_click(&space_click, t0));
        assert!(guard.should_ignore_allow_click(&enter_click, t0));
    }

    #[test]
    fn prompt_guard_disables_new_and_queued_prompts_for_500ms() {
        let mut guard = PromptGuard::default();
        let t0 = Instant::now();
        assert!(guard.can_decide("approval:inline", t0));

        assert_eq!(
            guard.observe(Some("approval:a"), t0),
            Some(Duration::from_millis(PROMPT_GUARD_MS))
        );
        assert!(!guard.can_decide("approval:a", t0));
        assert!(!guard.can_decide("approval:a", t0 + Duration::from_millis(499)));
        assert!(guard.can_decide("approval:a", t0 + Duration::from_millis(500)));
        assert_eq!(
            guard.observe(Some("approval:a"), t0 + Duration::from_millis(500)),
            None
        );

        // Next queued prompt resets the 500ms window immediately.
        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(
            guard.observe(Some("approval:b"), t1),
            Some(Duration::from_millis(PROMPT_GUARD_MS))
        );
        assert!(!guard.can_decide("approval:b", t1 + Duration::from_millis(200)));
        assert!(guard.can_decide("approval:b", t1 + Duration::from_millis(500)));
        assert_eq!(guard.observe(None, t1 + Duration::from_secs(1)), None);
        assert!(guard.can_decide("approval:b", t1));
    }

    #[test]
    fn dismissed_lan_stays_hidden_until_next_attempt() {
        let mut store = AppStore::default();
        store.snapshot.lan_requests = vec![lan("192.0.2.5", 10.0, false)];
        assert_eq!(pending_lan(&store).unwrap().address, "192.0.2.5");

        store.dismiss_lan("192.0.2.5".into(), 1, 10.0);
        assert!(pending_lan(&store).is_none());

        // Same attempt stays hidden.
        store.snapshot.lan_requests[0].attempts = 1;
        store.snapshot.lan_requests[0].last_seen = 10.0;
        assert!(pending_lan(&store).is_none());

        // Next attempt re-shows the prompt.
        store.snapshot.lan_requests[0].attempts = 2;
        store.snapshot.lan_requests[0].last_seen = 20.0;
        assert_eq!(pending_lan(&store).unwrap().address, "192.0.2.5");
    }

    #[test]
    fn expired_toast_only_fires_without_local_decision() {
        assert!(should_toast_expired(false, 1000, 1000));
        assert!(should_toast_expired(false, 999, 1000));
        assert!(!should_toast_expired(false, 1001, 1000));
        assert!(!should_toast_expired(true, 999, 1000));
    }
}
