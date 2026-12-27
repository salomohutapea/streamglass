//! Overlay host view mounted over the main workbench window.
//!
//! Renders active modal layers (command palette, shortcut sheet, welcome tour, walkthrough,
//! confirm dialogs), MCP approval and LAN device prompts, update banners, and toasts.
//! Toast expiration and undo-delete commits are owned by [`crate::workbench`]; this host only
//! refreshes active MCP approval countdowns.

use std::collections::HashSet;
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, Context, Div, Entity,
    FocusHandle, Global, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    Pixels, Render, SharedString, Styled as _, Subscription, Task, Window, div, ease_out_quint,
};

use super::command_palette::CommandPalette;
use super::onboarding;
use super::security_prompts;
use super::toasts::{self, UpdateCheckMode};
use super::walkthrough::WalkthroughTargets;
use crate::actions;
use crate::bridge::{ApprovalRequest, Toast, ToastIcon};
use crate::components::motion;
use crate::state::{ActiveOverlay, ClosingConfirm, ClosingSecurityPromptKind, StoreEvent};
use crate::theme::metrics;
use crate::theme::motion as motion_theme;
use crate::theme::{radii, space};
use crate::windows::ui;

/// Overlay housekeeping cadence for MCP approval countdown refreshes.
pub const OVERLAY_TICK: Duration = Duration::from_millis(250);

/// Whether any security prompt (MCP approval or unsuppressed LAN prompt) is currently showing.
#[must_use]
pub fn is_prompt_showing(cx: &App) -> bool {
    let s = crate::store(cx).read(cx);
    s.is_security_prompt_showing()
}

/// Show an overlay in the main window.
pub fn show(overlay: ActiveOverlay, cx: &mut App) {
    if overlay == ActiveOverlay::None {
        dismiss(cx);
        return;
    }
    let store = crate::store(cx);
    let opening_tour =
        overlay == ActiveOverlay::Onboarding && store.read(cx).overlay != ActiveOverlay::Onboarding;
    if opening_tour {
        onboarding::reset_tour_state(cx);
    }
    store.update(cx, |s, cx| {
        s.open_overlay(overlay);
        cx.emit(StoreEvent::MenuStateChanged);
        cx.notify();
    });
}

/// Close whatever overlay is open, playing the exit animation unless reduced motion is active.
pub fn dismiss(cx: &mut App) {
    dismiss_with_confirm(None, cx);
}

pub(super) fn dismiss_confirm(confirm: ClosingConfirm, cx: &mut App) {
    dismiss_with_confirm(Some(confirm), cx);
}

fn dismiss_with_confirm(confirm: Option<ClosingConfirm>, cx: &mut App) {
    let reduce = cx.reduce_motion();
    let store = crate::store(cx);
    let closing_gen = store.update(cx, |s, cx| {
        let exit_gen = s.begin_closing_overlay(confirm, reduce);
        cx.emit(StoreEvent::MenuStateChanged);
        cx.notify();
        exit_gen
    });
    if let Some(closing_gen) = closing_gen {
        schedule_finish_closing_overlay(closing_gen, cx);
    }
}

fn schedule_finish_closing_overlay(generation: u64, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(motion_theme::EXIT_MS))
            .await;
        cx.update(|cx| {
            let store = crate::store(cx);
            store.update(cx, |s, cx| {
                if s.finish_closing_overlay(generation) {
                    cx.notify();
                }
            });
        });
    })
    .detach();
}

pub(super) fn schedule_finish_closing_prompt(generation: u64, cx: &mut App) {
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(motion_theme::EXIT_MS))
            .await;
        cx.update(|cx| {
            let store = crate::store(cx);
            store.update(cx, |s, cx| {
                if s.finish_closing_prompt(generation) {
                    cx.notify();
                }
            });
        });
    })
    .detach();
}

fn prompt_key(kind: &ClosingSecurityPromptKind) -> String {
    match kind {
        ClosingSecurityPromptKind::Approval(a) => format!("approval:{}", a.id),
        ClosingSecurityPromptKind::Lan { request, .. } => format!("lan:{}", request.address),
    }
}

struct OverlayActionsRegistered;
impl Global for OverlayActionsRegistered {}

/// Register app-level handlers for overlay actions when no focused element handles them.
pub fn register_overlay_actions(cx: &mut App) {
    if cx.has_global::<OverlayActionsRegistered>() {
        return;
    }
    cx.set_global(OverlayActionsRegistered);
    let toggle_or_open = |target: ActiveOverlay, cx: &mut App| {
        let (current, blocked) = {
            let s = crate::store(cx).read(cx);
            let blocked = crate::workbench::root::shortcuts_blocked_state(
                &s.overlay,
                !s.approvals.is_empty(),
                security_prompts::pending_lan(s).is_some(),
            );
            (s.overlay.clone(), blocked)
        };
        if current == target && !is_prompt_showing(cx) {
            dismiss(cx);
        } else if !blocked {
            show(target, cx);
        }
    };
    cx.on_action(move |_: &actions::OpenCommandPalette, cx| {
        toggle_or_open(ActiveOverlay::CommandPalette, cx);
    });
    cx.on_action(move |_: &actions::OpenShortcutSheet, cx| {
        toggle_or_open(ActiveOverlay::ShortcutSheet, cx);
    });
    cx.on_action(|_: &actions::ShowWelcomeTour, cx| {
        let blocked = {
            let s = crate::store(cx).read(cx);
            crate::workbench::root::shortcuts_blocked_state(
                &s.overlay,
                !s.approvals.is_empty(),
                security_prompts::pending_lan(s).is_some(),
            )
        };
        if !blocked {
            show(ActiveOverlay::Onboarding, cx);
        }
    });
    cx.on_action(|_: &actions::ShowWalkthrough, cx| {
        let blocked = {
            let s = crate::store(cx).read(cx);
            crate::workbench::root::shortcuts_blocked_state(
                &s.overlay,
                !s.approvals.is_empty(),
                security_prompts::pending_lan(s).is_some(),
            )
        };
        if !blocked {
            show(ActiveOverlay::Walkthrough, cx);
        }
    });
    cx.on_action(|_: &actions::UndoDelete, cx| {
        let blocked = {
            let s = crate::store(cx).read(cx);
            crate::workbench::root::shortcuts_blocked_state(
                &s.overlay,
                !s.approvals.is_empty(),
                security_prompts::pending_lan(s).is_some(),
            )
        };
        if blocked {
            return;
        }
        let store = crate::store(cx);
        store.update(cx, |s, cx| {
            if s.undo_delete() {
                cx.notify();
            }
        });
    });
}

/// Overlay layer mounted as the last child of the main workbench root.
pub struct OverlayHost {
    palette: Option<Entity<CommandPalette>>,
    pub(super) onboarding_step: usize,
    pub(super) onboarding_tools_hovered: bool,
    pub(super) walkthrough_step: usize,
    pub(super) walkthrough_tip_height: Option<f32>,
    pub(super) overlay_epoch: u64,
    /// Focus for keyboard handling of modal prompts (Esc denies, arrow keys step tours).
    pub(super) focus: FocusHandle,
    pub(super) confirm_cancel_focus: FocusHandle,
    pub(super) confirm_ok_focus: FocusHandle,
    pub(super) prompt_deny_focus: FocusHandle,
    pub(super) prompt_allow_focus: FocusHandle,
    pub(super) sheet_close_focus: FocusHandle,
    restore_focus: Option<FocusHandle>,
    last_overlay: ActiveOverlay,
    last_overlay_is_palette: bool,
    backdrop_visible: bool,
    displayed_prompt: Option<ClosingSecurityPromptKind>,
    prev_approvals: Vec<ApprovalRequest>,
    guard_wake_key: Option<String>,
    scheduled_toast_exits: HashSet<u64>,
    pub(super) rendering_closing_gen: Option<u64>,
    focused_for: Option<String>,
    /// Approval-countdown ticker; alive only while MCP approvals are pending.
    tick_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl OverlayHost {
    /// Creates the overlay host, schedules approval countdown ticks, and triggers the initial
    /// update check and first-launch welcome tour if not yet completed.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        register_overlay_actions(cx);
        let store = crate::store(cx);
        let sub =
            cx.observe_in(&store, window, |this: &mut Self, store, window, cx| {
                let reduce = cx.reduce_motion();
                let (
                    overlay,
                    closing_overlay,
                    closing_toasts,
                    closing_prompt,
                    approvals,
                    live_prompt,
                ) = {
                    let s = store.read(cx);
                    let live_prompt = if s.closing_prompt.is_none() {
                        s.approvals
                            .first()
                            .cloned()
                            .map(ClosingSecurityPromptKind::Approval)
                            .or_else(|| {
                                security_prompts::pending_lan(s).map(|req| {
                                    ClosingSecurityPromptKind::Lan {
                                        request: req.clone(),
                                        device_name: s
                                            .device_names
                                            .get(&req.address)
                                            .filter(|n| **n != req.address)
                                            .cloned(),
                                        waiting: security_prompts::waiting_lan(
                                            &s.snapshot.lan_requests,
                                        )
                                        .into_iter()
                                        .filter(|r| {
                                            !security_prompts::is_lan_dismissed(r, &s.dismissed_lan)
                                        })
                                        .count()
                                        .saturating_sub(1),
                                        expiry: s.snapshot.settings.settings.lan_device_expiry,
                                    }
                                })
                            })
                    } else {
                        None
                    };
                    (
                        s.overlay.clone(),
                        s.closing_overlay.clone(),
                        s.closing_toasts.clone(),
                        s.closing_prompt.clone(),
                        s.approvals.clone(),
                        live_prompt,
                    )
                };
                // Detect approvals that disappeared because they timed out (not decided locally).
                let now = security_prompts::now_ms();
                let mut expired_titles = Vec::new();
                for prev in std::mem::replace(&mut this.prev_approvals, approvals.clone()) {
                    if !approvals.iter().any(|a| a.id == prev.id) {
                        let local = security_prompts::take_locally_decided(&prev.id, cx);
                        if security_prompts::should_toast_expired(local, prev.expires_at_ms, now) {
                            expired_titles.push(prev.title);
                        }
                    }
                }
                if !expired_titles.is_empty() {
                    let store = store.clone();
                    cx.defer(move |cx| {
                        store.update(cx, |s, cx| {
                            for title in expired_titles {
                                s.push_toast(
                                    Toast::new(format!("Denied automatically: {title}"))
                                        .with_icon(ToastIcon::Warning),
                                    None,
                                );
                            }
                            cx.notify();
                        });
                    });
                }
                if overlay == ActiveOverlay::Onboarding
                    && this.last_overlay != ActiveOverlay::Onboarding
                {
                    onboarding::reset_tour_state(cx);
                    this.onboarding_step = 0;
                    this.onboarding_tools_hovered = false;
                }
                if overlay != ActiveOverlay::Walkthrough {
                    this.walkthrough_tip_height = None;
                    let was_holding = cx
                        .try_global::<WalkthroughTargets>()
                        .is_some_and(|t| t.hold_sidebar);
                    if was_holding {
                        cx.default_global::<WalkthroughTargets>().hold_sidebar = false;
                        let store = store.clone();
                        cx.defer(move |cx| {
                            store.update(cx, |_, cx| cx.notify());
                        });
                    }
                }
                this.last_overlay = overlay.clone();
                let palette_closing = closing_overlay
                    .as_ref()
                    .is_some_and(|c| c.overlay == ActiveOverlay::CommandPalette);
                if overlay == ActiveOverlay::CommandPalette && !this.last_overlay_is_palette {
                    // Reopening while closing starts a fresh palette with empty query and fresh motion.
                    this.palette = None;
                } else if overlay != ActiveOverlay::CommandPalette && !palette_closing {
                    this.palette = None;
                }
                this.last_overlay_is_palette = overlay == ActiveOverlay::CommandPalette;
                if overlay == ActiveOverlay::None && closing_overlay.is_none() {
                    this.onboarding_step = 0;
                    this.onboarding_tools_hovered = false;
                    this.walkthrough_step = 0;
                    this.walkthrough_tip_height = None;
                }
                if !closing_toasts.is_empty() {
                    if reduce {
                        cx.defer(|cx| {
                            let store = crate::store(cx);
                            store.update(cx, |s, cx| {
                                if s.clear_closing_toasts() {
                                    cx.notify();
                                }
                            });
                        });
                    } else {
                        for ct in closing_toasts {
                            let exit_gen = ct.generation;
                            if this.scheduled_toast_exits.insert(exit_gen) {
                                cx.spawn(async move |this, cx| {
                                    cx.background_executor()
                                        .timer(Duration::from_millis(motion_theme::EXIT_MS))
                                        .await;
                                    let _ = this.update(cx, |this, cx| {
                                        this.scheduled_toast_exits.remove(&exit_gen);
                                        let store = crate::store(cx);
                                        store.update(cx, |s, cx| {
                                            if s.finish_closing_toast(exit_gen) {
                                                cx.notify();
                                            }
                                        });
                                    });
                                })
                                .detach();
                            }
                        }
                    }
                }
                // Keyed on what is on screen, not on `live_prompt`: that is `None` while an earlier
                // prompt fades out, which would briefly lift the guard from the next one.
                let guard_key = {
                    let s = store.read(cx);
                    s.approvals
                        .first()
                        .map(|a| security_prompts::approval_guard_key(&a.id))
                        .or_else(|| {
                            security_prompts::pending_lan(s)
                                .map(|r| security_prompts::lan_guard_key(&r.address))
                        })
                };
                if let Some(wait) = security_prompts::observe_prompt_guard(guard_key.as_deref(), cx)
                    && let Some(key) = guard_key
                {
                    this.schedule_guard_wake(key, wait, cx);
                }
                let prev_prompt = this.displayed_prompt.take();
                if let Some(prev) = prev_prompt
                    && closing_prompt.is_none()
                    && live_prompt.as_ref().map(prompt_key).as_deref()
                        != Some(prompt_key(&prev).as_str())
                    && !reduce
                {
                    cx.defer(move |cx| {
                        let store = crate::store(cx);
                        let exit_gen = store.update(cx, |s, cx| {
                            let g = s.begin_closing_prompt(prev, cx.reduce_motion());
                            cx.notify();
                            g
                        });
                        if let Some(exit_gen) = exit_gen {
                            schedule_finish_closing_prompt(exit_gen, cx);
                        }
                    });
                }
                this.displayed_prompt = live_prompt;
                this.focus_prompts(window, cx);
                this.ensure_tick(cx);
                cx.notify();
            });
        toasts::check_for_updates(UpdateCheckMode::Cached, cx);
        let focus = cx.focus_handle();
        let confirm_cancel_focus = cx.focus_handle().tab_stop(true).tab_index(0);
        let confirm_ok_focus = cx.focus_handle().tab_stop(true).tab_index(0);
        let prompt_deny_focus = cx.focus_handle();
        let prompt_allow_focus = cx.focus_handle();
        let sheet_close_focus = cx.focus_handle().tab_stop(true).tab_index(0);
        let first_launch = {
            let s = store.read(cx);
            !s.prefs.onboarding_done && s.overlay == ActiveOverlay::None
        };
        let (focused_for, last_overlay_is_palette) = if first_launch {
            show(ActiveOverlay::Onboarding, cx);
            focus.focus(window, cx);
            (Some("tour".to_string()), false)
        } else {
            (None, false)
        };
        let mut host = Self {
            palette: None,
            onboarding_step: 0,
            onboarding_tools_hovered: false,
            walkthrough_step: 0,
            walkthrough_tip_height: None,
            overlay_epoch: 1,
            focus,
            confirm_cancel_focus,
            confirm_ok_focus,
            prompt_deny_focus,
            prompt_allow_focus,
            sheet_close_focus,
            restore_focus: None,
            last_overlay: if first_launch {
                ActiveOverlay::Onboarding
            } else {
                ActiveOverlay::None
            },
            last_overlay_is_palette,
            backdrop_visible: first_launch,
            displayed_prompt: None,
            prev_approvals: store.read(cx).approvals.clone(),
            guard_wake_key: None,
            scheduled_toast_exits: HashSet::new(),
            rendering_closing_gen: None,
            focused_for,
            tick_task: None,
            _subscriptions: vec![sub],
        };
        host.ensure_tick(cx);
        host
    }

    pub(super) fn schedule_guard_wake(
        &mut self,
        key: String,
        wait: Duration,
        cx: &mut Context<Self>,
    ) {
        if self.guard_wake_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.guard_wake_key = Some(key.clone());
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                if this.guard_wake_key.as_deref() == Some(key.as_str()) {
                    this.guard_wake_key = None;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Run the 250 ms countdown refresh only while approvals are pending; it ends itself when
    /// the last approval is resolved, so an idle host schedules no timers.
    fn ensure_tick(&mut self, cx: &mut Context<Self>) {
        if self.tick_task.is_some() || crate::store(cx).read(cx).approvals.is_empty() {
            return;
        }
        self.tick_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(OVERLAY_TICK).await;
                let keep = this.update(cx, |this, cx| {
                    let keep = !crate::store(cx).read(cx).approvals.is_empty();
                    if keep {
                        cx.notify();
                    } else {
                        this.tick_task = None;
                    }
                    keep
                });
                if !matches!(keep, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Focus the host when a new modal prompt or tour appears so its keys work, and restore
    /// prior focus as soon as the modal/prompt closes (including entering its closing phase).
    fn focus_prompts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = crate::store(cx).read(cx);
        let (key, default_confirm_danger) = if let Some(a) = s.approvals.first() {
            (Some(format!("approval:{}", a.id)), None)
        } else if let Some(r) = security_prompts::pending_lan(s) {
            (Some(format!("lan:{}", r.address)), None)
        } else {
            match &s.overlay {
                ActiveOverlay::CommandPalette => (Some("palette".to_string()), None),
                ActiveOverlay::Onboarding => (Some("tour".to_string()), None),
                ActiveOverlay::Walkthrough => (Some("walkthrough".to_string()), None),
                ActiveOverlay::ShortcutSheet => (Some("sheet".to_string()), None),
                ActiveOverlay::Confirm { id } => {
                    let danger = super::confirm_dialog::is_confirm_danger(id, cx);
                    (Some(format!("confirm:{id}")), danger)
                }
                _ => (None, None),
            }
        };
        let is_palette = key.as_deref() == Some("palette");
        if key.is_some() && key != self.focused_for {
            if self.focused_for.is_none() && self.restore_focus.is_none() {
                self.restore_focus = window.focused(cx).filter(|h| {
                    *h != self.focus
                        && *h != self.confirm_cancel_focus
                        && *h != self.confirm_ok_focus
                        && *h != self.prompt_deny_focus
                        && *h != self.prompt_allow_focus
                        && *h != self.sheet_close_focus
                });
            }
            self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
            if is_palette {
                // Back from a security prompt that covered an already open palette.
                if let Some(palette) = self.palette.clone() {
                    palette.update(cx, |p, cx| p.focus_input(window, cx));
                }
            } else {
                if let Some(danger) = default_confirm_danger {
                    if danger {
                        self.confirm_cancel_focus.focus(window, cx);
                    } else {
                        self.confirm_ok_focus.focus(window, cx);
                    }
                } else {
                    self.focus.focus(window, cx);
                }
            }
        } else if key.is_none() && self.focused_for.is_some() {
            if let Some(prev) = self.restore_focus.take() {
                if prev.is_rendered(window) {
                    prev.focus(window, cx);
                } else {
                    window.blur(cx);
                }
            } else if self.focus.contains_focused(window, cx)
                || self.focused_for.as_deref() == Some("palette")
            {
                window.blur(cx);
            }
        }
        self.focused_for = key;
    }

    /// Dimmed, occluding backdrop with a reduced-motion-safe entrance fade (or exit fade while
    /// closing); clicking it runs `on_click`. It is a sibling painted below the dialog, so the
    /// dialog's own hitbox wins for every press inside it and only presses outside the dialog
    /// reach the backdrop.
    pub(super) fn backdrop(
        &self,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        if let Some(exit_gen) = self.rendering_closing_gen {
            return motion::fade_out(
                div().absolute().inset_0().bg(p.dialog_backdrop.to_hsla()),
                SharedString::from(format!("backdrop-out-{exit_gen}")),
                motion_theme::EXIT_MS,
            )
            .into_any_element();
        }
        let base = div()
            .absolute()
            .inset_0()
            .bg(p.dialog_backdrop.to_hsla())
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
            );
        if self.backdrop_visible {
            return base.into_any_element();
        }
        motion::fade_in(
            base,
            SharedString::from(format!("backdrop-in-{}", self.overlay_epoch)),
            motion_theme::DIALOG_IN_MS,
        )
        .into_any_element()
    }

    /// Styled dialog card of `width` (call [`Self::present_dialog`] to center and animate it).
    pub(super) fn dialog(width: f32, window: &Window, cx: &App) -> Div {
        Self::dialog_card(width, true, window, cx)
    }

    /// Styled dialog card of `width`; passes `occlude = false` while closing so pointer input
    /// passes straight through to the workbench beneath.
    pub(super) fn dialog_card(width: f32, occlude: bool, window: &Window, cx: &App) -> Div {
        let p = ui::palette(cx);
        let viewport = window.viewport_size();
        let width = px(width).min(viewport.width - px(metrics::OVERLAY_VIEWPORT_GUTTER));
        div()
            .w(width)
            .max_h(viewport.height - px(metrics::OVERLAY_VIEWPORT_GUTTER))
            .flex()
            .flex_col()
            .flex_none()
            .rounded(px(radii::DIALOG))
            .border_1()
            .border_color(p.line_strong.to_hsla())
            .bg(p.panel.to_hsla())
            .shadow_lg()
            .overflow_hidden()
            // Sibling above the backdrop: `.occlude()` keeps hits from reaching the backdrop
            // while letting MouseDown bubble to the modal wrapper's `.track_focus(&self.focus)`.
            .when(occlude, |d| d.occlude())
    }

    /// Mount `dialog` centered (or offset `top` from the viewport top) over an animated backdrop.
    pub(super) fn present_dialog(
        &self,
        dialog: Div,
        top: Option<Pixels>,
        on_backdrop: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let animated: AnyElement = if let Some(exit_gen) = self.rendering_closing_gen {
            dialog
                .relative()
                .with_animation(
                    SharedString::from(format!("dialog-out-{exit_gen}")),
                    Animation::new(Duration::from_millis(motion_theme::EXIT_MS))
                        .with_easing(ease_out_quint()),
                    |el, d| {
                        el.opacity(1.0 - d)
                            .top(px(motion_theme::DIALOG_SLIDE_PX * d))
                    },
                )
                .into_any_element()
        } else {
            motion::fade_slide_up(
                dialog,
                SharedString::from(format!("dialog-in-{}", self.overlay_epoch)),
                motion_theme::DIALOG_SLIDE_PX,
                motion_theme::DIALOG_IN_MS,
            )
            .into_any_element()
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .when_some(top, |d, top| {
                d.items_start()
                    .pt(top)
                    .px(px(space::XXL))
                    .pb(px(space::XXL))
            })
            .when(top.is_none(), |d| d.items_center().p(px(space::XXL)))
            .child(self.backdrop(on_backdrop, cx))
            .child(animated)
            .into_any_element()
    }
}

impl Render for OverlayHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (overlay, closing_overlay, closing_prompt, has_approval, lan) = {
            let s = crate::store(cx).read(cx);
            (
                s.overlay.clone(),
                s.closing_overlay.clone(),
                s.closing_prompt.clone(),
                !s.approvals.is_empty(),
                security_prompts::pending_lan(s).cloned(),
            )
        };
        self.rendering_closing_gen = None;
        let palette_mounted = overlay == ActiveOverlay::CommandPalette
            || (!overlay.is_host_overlay()
                && closing_overlay
                    .as_ref()
                    .is_some_and(|c| c.overlay == ActiveOverlay::CommandPalette));
        let modal: Option<AnyElement> = match overlay {
            ActiveOverlay::CommandPalette => {
                let palette = self
                    .palette
                    .get_or_insert_with(|| cx.new(|cx| CommandPalette::new(window, cx)))
                    .clone();
                Some(
                    div()
                        .absolute()
                        .inset_0()
                        .child(self.backdrop(|_, _, cx| dismiss(cx), cx))
                        .child(palette)
                        .into_any_element(),
                )
            }
            ActiveOverlay::ShortcutSheet => Some(self.render_shortcut_sheet(window, cx)),
            ActiveOverlay::Onboarding => Some(self.render_onboarding(window, cx)),
            ActiveOverlay::Walkthrough => Some(self.render_walkthrough(window, cx)),
            ActiveOverlay::Confirm { .. } => self.render_confirm(window, cx),
            _ => match closing_overlay {
                Some(closing) => {
                    self.rendering_closing_gen = Some(closing.generation);
                    let rendered = match closing.overlay {
                        ActiveOverlay::CommandPalette => self.palette.clone().map(|palette| {
                            div()
                                .absolute()
                                .inset_0()
                                .child(self.backdrop(|_, _, _| {}, cx))
                                .child(palette)
                                .into_any_element()
                        }),
                        ActiveOverlay::ShortcutSheet => {
                            Some(self.render_shortcut_sheet(window, cx))
                        }
                        ActiveOverlay::Onboarding => Some(self.render_onboarding(window, cx)),
                        ActiveOverlay::Walkthrough => Some(
                            motion::fade_out(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .child(self.render_walkthrough(window, cx)),
                                SharedString::from(format!(
                                    "walkthrough-out-{}",
                                    closing.generation
                                )),
                                motion_theme::EXIT_MS,
                            )
                            .into_any_element(),
                        ),
                        ActiveOverlay::Confirm { .. } => closing
                            .confirm
                            .as_ref()
                            .map(|confirm| self.render_closing_confirm(confirm, window, cx)),
                        _ => None,
                    };
                    self.rendering_closing_gen = None;
                    rendered
                }
                None => None,
            },
        };
        let modal_open = overlay.is_host_overlay();
        let prompt_open = has_approval || lan.is_some();
        let prompt: Option<AnyElement> = if has_approval {
            self.render_approval(window, cx)
        } else if let Some(req) = lan {
            Some(self.render_lan_prompt(req, window, cx))
        } else if let Some(closing) = closing_prompt {
            self.rendering_closing_gen = Some(closing.generation);
            let rendered = match closing.kind {
                ClosingSecurityPromptKind::Approval(req) => {
                    Some(self.render_closing_approval(&req, window, cx))
                }
                ClosingSecurityPromptKind::Lan {
                    request,
                    device_name,
                    waiting,
                    expiry,
                } => Some(self.render_closing_lan_prompt(
                    &request,
                    device_name,
                    waiting,
                    expiry,
                    window,
                    cx,
                )),
            };
            self.rendering_closing_gen = None;
            rendered
        } else {
            None
        };
        self.backdrop_visible = modal_open || prompt_open;
        // Keep `.track_focus` only on mounted modal/prompt layers: placing it on this always-on
        // full-window root registers a bubble-phase `MouseDown` focus handler that calls
        // `window.prevent_default()` ahead of the toolbar's `window_drag_bar` and blocks dragging.
        div()
            .absolute()
            .inset_0()
            .children(modal)
            .when(!palette_mounted, |d| {
                d.child(crate::components::glass_park_scope("ov-palette"))
            })
            .children(prompt)
            .child(self.render_toasts(cx))
    }
}
