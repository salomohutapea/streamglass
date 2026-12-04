//! Overlay host view mounted over the main workbench window.
//!
//! Renders active modal layers (command palette, shortcut sheet, welcome tour, walkthrough,
//! confirm dialogs), MCP approval and LAN device prompts, update banners, and toasts.
//! Toast expiration and undo-delete commits are owned by [`crate::workbench`]; this host only
//! refreshes active MCP approval countdowns.

use std::time::Duration;

use crate::zoom::{fixed_px, px};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FocusHandle, Global,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels, Render,
    SharedString, Styled as _, Subscription, Task, Window, div,
};

use super::command_palette::CommandPalette;
use super::security_prompts;
use super::toasts::{self, UpdateCheckMode};
use crate::actions;
use crate::components::motion;
use crate::state::{ActiveOverlay, StoreEvent};
use crate::theme::metrics;
use crate::theme::motion as motion_theme;
use crate::theme::radii;
use crate::windows::ui;

/// Overlay housekeeping cadence for MCP approval countdown refreshes.
pub const OVERLAY_TICK: Duration = Duration::from_millis(250);

/// Show an overlay in the main window.
pub fn show(overlay: ActiveOverlay, cx: &mut App) {
    let store = crate::store(cx);
    store.update(cx, |s, cx| {
        s.overlay = overlay;
        cx.emit(StoreEvent::MenuStateChanged);
        cx.notify();
    });
}

/// Close whatever overlay is open.
pub fn dismiss(cx: &mut App) {
    show(ActiveOverlay::None, cx);
}

struct OverlayActionsRegistered;
impl Global for OverlayActionsRegistered {}

/// Register app-level handlers for overlay actions when no focused element handles them.
pub fn register_overlay_actions(cx: &mut App) {
    if cx.has_global::<OverlayActionsRegistered>() {
        return;
    }
    cx.set_global(OverlayActionsRegistered);
    cx.on_action(|_: &actions::OpenCommandPalette, cx| show(ActiveOverlay::CommandPalette, cx));
    cx.on_action(|_: &actions::OpenShortcutSheet, cx| show(ActiveOverlay::ShortcutSheet, cx));
    cx.on_action(|_: &actions::ShowWelcomeTour, cx| show(ActiveOverlay::Onboarding, cx));
    cx.on_action(|_: &actions::ShowWalkthrough, cx| show(ActiveOverlay::Walkthrough, cx));
    cx.on_action(|_: &actions::UndoDelete, cx| {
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
    pub(super) walkthrough_step: usize,
    pub(super) overlay_epoch: u64,
    /// Focus for keyboard handling of modal prompts (Esc denies, arrow keys step tours).
    pub(super) focus: FocusHandle,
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
        let sub = cx.observe_in(&store, window, |this: &mut Self, store, window, cx| {
            let overlay = store.read(cx).overlay.clone();
            if overlay != ActiveOverlay::CommandPalette {
                this.palette = None;
            }
            if overlay == ActiveOverlay::None {
                this.onboarding_step = 0;
                this.walkthrough_step = 0;
            }
            this.focus_prompts(window, cx);
            this.ensure_tick(cx);
            cx.notify();
        });
        toasts::check_for_updates(UpdateCheckMode::Cached, cx);
        let focus = cx.focus_handle();
        let first_launch = {
            let s = store.read(cx);
            !s.prefs.onboarding_done && s.overlay == ActiveOverlay::None
        };
        let focused_for = if first_launch {
            show(ActiveOverlay::Onboarding, cx);
            focus.focus(window, cx);
            Some("tour".to_string())
        } else {
            None
        };
        let mut host = Self {
            palette: None,
            onboarding_step: 0,
            walkthrough_step: 0,
            overlay_epoch: 1,
            focus,
            focused_for,
            tick_task: None,
            _subscriptions: vec![sub],
        };
        host.ensure_tick(cx);
        host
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

    /// Focus the host when a new modal prompt or tour appears so its keys work.
    fn focus_prompts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let s = crate::store(cx).read(cx);
        let key = match &s.overlay {
            ActiveOverlay::CommandPalette => Some("palette".to_string()),
            ActiveOverlay::Onboarding => Some("tour".to_string()),
            ActiveOverlay::Walkthrough => Some("walkthrough".to_string()),
            ActiveOverlay::ShortcutSheet => Some("sheet".to_string()),
            ActiveOverlay::Confirm { id } => Some(format!("confirm:{id}")),
            _ => s
                .approvals
                .first()
                .map(|a| format!("approval:{}", a.id))
                .or_else(|| security_prompts::pending_lan(s).map(|r| format!("lan:{}", r.address))),
        };
        if key.is_some() && key != self.focused_for {
            self.overlay_epoch = self.overlay_epoch.wrapping_add(1);
            if !matches!(s.overlay, ActiveOverlay::CommandPalette) {
                self.focus.focus(window, cx);
            }
        }
        self.focused_for = key;
    }

    /// Dimmed, occluding backdrop with a reduced-motion-safe entrance fade; clicking it runs
    /// `on_click`. It is a sibling painted below the dialog, so the dialog's own hitbox wins
    /// for every press inside it and only presses outside the dialog reach the backdrop.
    pub(super) fn backdrop(
        &self,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = ui::palette(cx);
        motion::fade_in(
            div()
                .absolute()
                .inset_0()
                .bg(p.dialog_backdrop.to_hsla())
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| on_click(this, window, cx)),
                ),
            SharedString::from(format!("backdrop-in-{}", self.overlay_epoch)),
            motion_theme::DIALOG_IN_MS,
        )
        .into_any_element()
    }

    /// Styled dialog card of `width` (call [`Self::present_dialog`] to center and animate it).
    pub(super) fn dialog(width: f32, window: &Window, cx: &App) -> Div {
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
            .occlude()
    }

    /// Mount `dialog` centered (or offset `top` from the viewport top) over an animated backdrop.
    pub(super) fn present_dialog(
        &self,
        dialog: Div,
        top: Option<Pixels>,
        on_backdrop: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let animated = motion::fade_slide_up(
            dialog,
            SharedString::from(format!("dialog-in-{}", self.overlay_epoch)),
            10.0,
            motion_theme::DIALOG_IN_MS,
        );
        div()
            .absolute()
            .inset_0()
            .flex()
            .justify_center()
            .when_some(top, |d, top| {
                d.items_start().pt(top).px(px(20.0)).pb(px(20.0))
            })
            .when(top.is_none(), |d| d.items_center().p(px(20.0)))
            .child(self.backdrop(on_backdrop, cx))
            .child(animated)
            .into_any_element()
    }
}

impl Render for OverlayHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (overlay, has_approval, lan) = {
            let s = crate::store(cx).read(cx);
            (
                s.overlay.clone(),
                !s.approvals.is_empty(),
                security_prompts::pending_lan(s).cloned(),
            )
        };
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
            _ => None,
        };
        let prompt: Option<AnyElement> = if modal.is_some() {
            None
        } else if has_approval {
            self.render_approval(window, cx)
        } else {
            lan.map(|req| self.render_lan_prompt(req, window, cx))
        };
        // Keep `.track_focus` only on mounted modal/prompt layers: placing it on this always-on
        // full-window root registers a bubble-phase `MouseDown` focus handler that calls
        // `window.prevent_default()` ahead of the toolbar's `window_drag_bar` and blocks dragging.
        div()
            .absolute()
            .inset_0()
            .children(toasts::update_banner("main-update", cx).map(|b| {
                div()
                    .absolute()
                    .top(fixed_px(metrics::TOOLBAR_HEIGHT))
                    .left_0()
                    .right_0()
                    .child(b)
            }))
            .children(modal)
            .children(prompt)
            .child(self.render_toasts(cx))
    }
}
