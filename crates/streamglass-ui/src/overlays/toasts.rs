//! Toasts and the update banner (`style.css:176-179`, `Banner.tsx`, spec §3.J, §M.9).
//!
//! Toasts sit bottom-right (16px inset, max 340px, 9px radius) with an icon (trash for
//! "…deleted", check for "Copied…", shield otherwise), the message, an optional action
//! ("Undo" for deletes) and a dismiss ×. They last 5s and are held while hovered. A pending
//! delete is committed to the engine only when its toast goes away.
//!
//! §M.9 fix: the update check runs from the main window's [`super::OverlayHost`] and the
//! banner renders there (and in Tools), so an available update is actually shown.

use std::time::{Duration, Instant};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, Context, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    div, ease_out_quint,
};

use super::OverlayHost;
use crate::bridge::ToastIcon;
use crate::components::{
    GlassLayer, GlassRadius, GlassSpec, GlassStyle, focusable_button, glass, glass_capsule,
    glass_scope_begin, glass_scope_sweep, motion,
};
use crate::theme::motion as motion_theme;
use crate::theme::{BannerTone, metrics, radii, space, typography};
use crate::windows::ui;
use crate::workbench::common;

/// Whether an update check uses cached status or forces a fresh fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheckMode {
    Cached,
    Force,
}

/// Returns the fallback text glyph corresponding to `icon`.
#[must_use]
pub fn toast_glyph(icon: ToastIcon) -> &'static str {
    match icon {
        ToastIcon::Deleted => "🗑",
        ToastIcon::Copied => "✓",
        ToastIcon::Shield => "⛨",
        ToastIcon::Info => "i",
        ToastIcon::Warning => "!",
    }
}

/// Formats the release announcement shown in the update banner.
#[must_use]
pub fn update_banner_text(version: &str) -> String {
    format!(
        "Streamglass {} is available.",
        version.trim_start_matches('v')
    )
}

/// Ask the engine for update status off the main thread and store it.
pub fn check_for_updates(mode: UpdateCheckMode, cx: &mut App) {
    let bridge = crate::bridge(cx);
    let force = mode == UpdateCheckMode::Force;
    let task = cx
        .background_executor()
        .spawn(async move { bridge.update_status(force) });
    cx.spawn(async move |cx| {
        if let Ok(update) = task.await {
            cx.update(|cx| {
                let store = crate::store(cx);
                store.update(cx, |s, cx| {
                    s.update = update;
                    cx.notify();
                });
            });
        }
    })
    .detach();
}

/// The update banner, when an update is available and not dismissed.
#[must_use]
pub fn update_banner(id: &'static str, cx: &App) -> Option<AnyElement> {
    let update = crate::store(cx).read(cx).visible_update().cloned()?;
    let p = ui::palette(cx);
    let (version, url) = (update.version.clone(), update.url.clone());
    Some(
        div()
            .id(id)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(space::LG))
            .py(px(metrics::BANNER_PADDING.0))
            .px(px(metrics::BANNER_PADDING.1))
            .text_size(px(typography::BANNER))
            .bg(p.banner_fill(BannerTone::Info).to_hsla())
            .border_b_1()
            .border_color(p.banner_border(BannerTone::Info).to_hsla())
            .child(ui::icon(
                IconName::ArrowUp,
                metrics::ICON_MD,
                p.banner_tone(BannerTone::Info),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .child(SharedString::from(update_banner_text(&update.version))),
            )
            .child(
                Button::new(SharedString::from(format!("{id}-download")))
                    .small()
                    .px(px(space::LG))
                    .primary()
                    .label("Download")
                    .cursor_pointer()
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            )
            .child(
                Button::new(SharedString::from(format!("{id}-dismiss")))
                    .small()
                    .ghost()
                    .label("Dismiss")
                    .cursor_pointer()
                    .on_click(move |_, _, cx| {
                        let version = version.clone();
                        let store = crate::store(cx);
                        store.update(cx, |s, cx| {
                            s.prefs.update_dismissed = Some(version);
                            s.save_prefs();
                            cx.notify();
                        });
                    }),
            )
            .into_any_element(),
    )
}

impl OverlayHost {
    pub(super) fn render_toasts(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = ui::palette(cx);
        let glass_active = glass::is_active(cx);
        let reduce_motion = cx.reduce_motion();
        let (toasts, closing_toasts) = {
            let s = crate::store(cx).read(cx);
            (
                s.toasts.clone(),
                if reduce_motion {
                    Vec::new()
                } else {
                    s.closing_toasts.clone()
                },
            )
        };
        let items = closing_toasts
            .into_iter()
            .map(|ct| (ct.entry, Some(ct.generation)))
            .chain(toasts.into_iter().map(|entry| (entry, None)));
        // Sit above the 26px status bar so its pills (network conditioning, …) stay visible.
        let mut stack = div()
            .absolute()
            .right(px(metrics::TOAST_INSET))
            .bottom(px(metrics::TOAST_INSET + metrics::FOOTER_HEIGHT))
            .flex()
            .flex_col()
            .gap(px(space::MD))
            .items_end()
            .child(glass_scope_begin("ov-toast"));
        for (idx, (entry, closing_gen)) in items.enumerate() {
            let closing = closing_gen.is_some();
            let (id, delete_tick) = (entry.id, entry.delete_tick);
            let (glyph, tone) = match entry.toast.icon {
                ToastIcon::Deleted => (IconName::Trash, p.danger),
                ToastIcon::Copied => (IconName::Check, p.q_ok),
                ToastIcon::Shield => (IconName::ShieldCheck, p.accent),
                ToastIcon::Info => (IconName::Info, p.accent),
                ToastIcon::Warning => (IconName::TriangleAlert, p.q_warn),
            };
            let use_glass_slot = idx < 4;
            let toast = div()
                .id(SharedString::from(format!("toast-{id}")))
                .max_w(px(metrics::TOAST_MAX_WIDTH))
                .flex()
                .items_center()
                .gap(px(space::LG))
                .px(px(space::LG))
                .py(px(space::LG))
                .rounded(px(radii::TOAST))
                .when(!use_glass_slot, |d| {
                    d.border_1()
                        .border_color(p.line.to_hsla())
                        .bg(p.raised.to_hsla())
                        .shadow_md()
                })
                .when(use_glass_slot && !glass_active, |d| d.shadow_md())
                .when(!closing, |d| {
                    d.occlude().on_hover(move |hovered, _, cx| {
                        let hovered = *hovered;
                        let store = crate::store(cx);
                        store.update(cx, |s, _| {
                            if let Some(t) = s.toasts.iter_mut().find(|t| t.id == id) {
                                t.held = hovered;
                                if !hovered {
                                    t.shown_at = Instant::now();
                                }
                            }
                        });
                    })
                })
                .child(ui::icon(glyph, 15.0, tone))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(typography::BASE))
                        .line_height(px(17.0))
                        .child(SharedString::from(entry.toast.message.clone())),
                )
                .when_some(entry.toast.action.clone(), |d, action| {
                    let action_label = SharedString::from(action);
                    let btn = div()
                        .id(SharedString::from(format!("toast-action-{id}")))
                        .h(px(metrics::CONTROL_SM))
                        .px(px(space::MD))
                        .flex()
                        .items_center()
                        .gap(px(space::XS))
                        .rounded(px(radii::BADGE))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.accent.to_hsla())
                        .child(action_label.clone())
                        .when(delete_tick.is_some(), |d| d.child(ui::kbd("⌘Z", &p)));
                    d.child(if closing {
                        btn
                    } else {
                        focusable_button(btn, &p)
                            .aria_label(action_label)
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover.to_hsla()))
                            .active(|s| s.bg(p.accent.mix(p.bg, 18.0).to_hsla()))
                            .on_click(move |_, _, cx| {
                                let reduce = cx.reduce_motion();
                                let store = crate::store(cx);
                                store.update(cx, |s, cx| {
                                    if delete_tick.is_some() {
                                        s.undo_delete();
                                    } else {
                                        s.dismiss_toast(id);
                                    }
                                    if reduce {
                                        s.clear_closing_toasts();
                                    }
                                    cx.notify();
                                });
                            })
                    })
                })
                .child({
                    let group_name = SharedString::from(format!("toast-x-group-{id}"));
                    let btn = div()
                        .id(SharedString::from(format!("toast-x-{id}")))
                        .group(group_name.clone())
                        .size(px(metrics::CONTROL_SM))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(radii::BADGE))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(p.muted.to_hsla())
                                .group_hover(group_name, |s| s.text_color(p.text.to_hsla()))
                                .child(Icon::new(IconName::X).with_size(px(metrics::ICON_SM))),
                        );
                    if closing {
                        btn
                    } else {
                        focusable_button(btn, &p)
                            .aria_label("Dismiss notification")
                            .cursor_pointer()
                            .hover(|s| s.bg(p.hover.to_hsla()))
                            .active(|s| s.bg(p.line.to_hsla()))
                            .on_click(move |_, _, cx| {
                                let reduce = cx.reduce_motion();
                                let store = crate::store(cx);
                                let commit = store.update(cx, |s, cx| {
                                    let commit = s.dismiss_toast(id);
                                    if reduce {
                                        s.clear_closing_toasts();
                                    }
                                    cx.notify();
                                    commit
                                });
                                if let Some(ids) = commit {
                                    common::commit_delete(ids, cx);
                                }
                            })
                    }
                });
            let toast: AnyElement = if use_glass_slot {
                glass_capsule(
                    SharedString::from(format!("ov-toast-{idx}")),
                    GlassSpec {
                        style: GlassStyle::Regular,
                        radius: GlassRadius::Fixed(radii::TOAST),
                        tint: Some(p.raised.opacity(0.45)),
                        layer: GlassLayer::Overlay,
                        scope: "ov-toast",
                        fallback_bg: p.raised,
                        fallback_border: Some(p.line),
                    },
                    toast,
                )
            } else {
                toast.into_any_element()
            };
            if let Some(exit_gen) = closing_gen {
                stack = stack.child(
                    div().relative().child(toast).with_animation(
                        SharedString::from(format!("toast-out-{id}-{exit_gen}")),
                        Animation::new(Duration::from_millis(motion_theme::EXIT_MS))
                            .with_easing(ease_out_quint()),
                        |el, d| el.opacity(1.0 - d).top(px(motion_theme::MENU_SLIDE_PX * d)),
                    ),
                );
            } else {
                // Reduced-motion-safe entrance (final frame only when the OS asks for less motion).
                stack = stack.child(motion::fade_slide_up(
                    div().child(toast),
                    SharedString::from(format!("toast-in-{id}")),
                    motion_theme::DIALOG_SLIDE_PX,
                    motion_theme::TOAST_IN_MS,
                ));
            }
        }
        stack
            .child(glass_scope_sweep("ov-toast"))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::Toast;
    use crate::state::AppStore;
    use streamglass_platform::updater::UpdateInfo;

    #[test]
    fn glyphs_follow_the_toast_icon_rule() {
        assert_eq!(toast_glyph(Toast::new("3 requests deleted").icon), "🗑");
        assert_eq!(toast_glyph(Toast::new("Copied cURL").icon), "✓");
        assert_eq!(toast_glyph(Toast::new("Saved").icon), "⛨");
    }

    #[test]
    fn update_banner_is_reachable_until_dismissed() {
        let mut store = AppStore::default();
        store.update = Some(UpdateInfo {
            version: "1.1.5".into(),
            url: "https://example.invalid/r".into(),
        });
        assert!(store.visible_update().is_some());
        assert_eq!(
            update_banner_text("v1.1.5"),
            "Streamglass 1.1.5 is available."
        );
        store.prefs.update_dismissed = Some("1.1.5".into());
        assert!(store.visible_update().is_none());
    }

    #[test]
    fn undo_restores_and_dismiss_commits() {
        let mut store = AppStore::default();
        store.request_delete(vec!["a".into()]);
        assert!(store.undo_delete());
        assert!(store.toasts.is_empty() && store.pending_delete.is_none());
        store.request_delete(vec!["b".into()]);
        let id = store.toasts.back().unwrap().id;
        assert_eq!(store.dismiss_toast(id), Some(vec!["b".to_string()]));
    }
}
