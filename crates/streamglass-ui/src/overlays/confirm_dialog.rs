//! Confirm dialog (`confirm-dialog.tsx`, `confirm-dialog.css`, spec §3.J): the in-app
//! replacement for `window.confirm`.
//!
//! 400px `alertdialog`: a danger glyph (when `danger`), a 13px/600 title, a 12px muted message
//! and a footer on `--sidebar` with Cancel and the confirm button (primary, or danger-tinted).
//! Esc and a backdrop click cancel; Enter or the confirm button confirms. The callback gets
//! `true` only for an explicit confirm. Requests queue: the next one shows when one resolves.

use std::collections::VecDeque;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, FontWeight, Global, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, div,
};

use super::OverlayHost;
use crate::components::DialogFooter;
use crate::state::ActiveOverlay;
use crate::theme::{metrics, radii, typography};
use crate::windows::ui;

/// Confirmation dialog specification (`ConfirmOptions`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    /// Dialog heading text.
    pub title: String,
    /// Optional explanatory body copy.
    pub message: Option<String>,
    /// Label for the primary confirm action.
    pub confirm_label: String,
    /// Label for the dismiss/cancel action.
    pub cancel_label: String,
    /// Styles the confirm button as a destructive action.
    pub danger: bool,
}

impl ConfirmRequest {
    /// Creates a new confirmation request with default `"Cancel"` secondary action.
    #[must_use]
    pub fn new(title: impl Into<String>, confirm_label: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            message: None,
            confirm_label: confirm_label.into(),
            cancel_label: "Cancel".into(),
            danger: false,
        }
    }

    /// Sets the optional explanatory message below the title.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Overrides the cancel button label.
    #[must_use]
    pub fn cancel_label(mut self, label: impl Into<String>) -> Self {
        self.cancel_label = label.into();
        self
    }

    /// Marks the action as destructive (danger tint and warning glyph).
    #[must_use]
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

/// Result callback; `true` only when the confirm button (or Enter) was used.
pub type ConfirmCallback = Box<dyn FnOnce(bool, &mut Window, &mut App)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfirmOutcome {
    Cancelled,
    Confirmed,
}

/// FIFO of open confirm requests; generic over the callback so it is testable without a window.
pub struct ConfirmQueue<F = ConfirmCallback> {
    next_id: u64,
    entries: VecDeque<(String, ConfirmRequest, F)>,
}

impl<F> Default for ConfirmQueue<F> {
    fn default() -> Self {
        Self {
            next_id: 0,
            entries: VecDeque::new(),
        }
    }
}

impl<F> ConfirmQueue<F> {
    /// Queue a request and return its id.
    pub fn push(&mut self, request: ConfirmRequest, callback: F) -> String {
        self.next_id += 1;
        let id = format!("confirm-{}", self.next_id);
        self.entries.push_back((id.clone(), request, callback));
        id
    }

    /// Returns the queued request for `id`, if present.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&ConfirmRequest> {
        self.entries
            .iter()
            .find(|(entry_id, ..)| entry_id == id)
            .map(|(_, req, _)| req)
    }

    /// Remove a request, returning its callback.
    pub fn take(&mut self, id: &str) -> Option<F> {
        let index = self
            .entries
            .iter()
            .position(|(entry_id, ..)| entry_id == id)?;
        self.entries.remove(index).map(|(.., callback)| callback)
    }

    /// The request that should be shown now.
    #[must_use]
    pub fn front_id(&self) -> Option<&str> {
        self.entries.front().map(|(entry_id, ..)| entry_id.as_str())
    }

    /// Returns the number of queued confirmation requests.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no confirmation requests are pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Default)]
struct ConfirmState(ConfirmQueue);
impl Global for ConfirmState {}

/// Ask for confirmation in the main window; `on_result` runs once with the answer.
/// Returns the request id (`ActiveOverlay::Confirm { id }`).
pub fn confirm(
    request: ConfirmRequest,
    on_result: impl FnOnce(bool, &mut Window, &mut App) + 'static,
    cx: &mut App,
) -> String {
    let id = cx
        .default_global::<ConfirmState>()
        .0
        .push(request, Box::new(on_result));
    let showing = matches!(
        &crate::store(cx).read(cx).overlay,
        ActiveOverlay::Confirm { id: active_id }
            if cx.global::<ConfirmState>().0.get(active_id).is_some()
    );
    if !showing {
        // Unanswered earlier requests (overlay replaced meanwhile) come back first.
        let front = cx
            .global::<ConfirmState>()
            .0
            .front_id()
            .unwrap_or(&id)
            .to_string();
        super::show(ActiveOverlay::Confirm { id: front }, cx);
    }
    id
}

/// Resolve request `id`: show the next queued request (or close), then run the callback.
fn resolve(id: &str, outcome: ConfirmOutcome, window: &mut Window, cx: &mut App) {
    if !cx.has_global::<ConfirmState>() {
        return;
    }
    let Some(callback) = cx.global_mut::<ConfirmState>().0.take(id) else {
        return;
    };
    match cx.global::<ConfirmState>().0.front_id().map(str::to_string) {
        Some(next) => super::show(ActiveOverlay::Confirm { id: next }, cx),
        None => super::dismiss(cx),
    }
    callback(outcome == ConfirmOutcome::Confirmed, window, cx);
}

impl OverlayHost {
    pub(super) fn render_confirm(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let ActiveOverlay::Confirm { id } = crate::store(cx).read(cx).overlay.clone() else {
            return None;
        };
        let request = cx
            .try_global::<ConfirmState>()
            .and_then(|s| s.0.get(&id))
            .cloned()?;
        let p = ui::palette(cx);
        let backdrop_id = id.clone();
        let key_id = id.clone();
        let (cancel_id, ok_id) = (id.clone(), id.clone());
        let dialog = Self::dialog(metrics::CONFIRM_WIDTH, window, cx)
            .child(
                div()
                    .flex()
                    .gap(px(12.0))
                    .items_start()
                    .p(px(18.0))
                    .when(request.danger, |d| {
                        d.child(
                            div()
                                .size(px(32.0))
                                .flex_none()
                                .rounded_full()
                                .bg(p.danger.mix(p.bg, 14.0).to_hsla())
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(ui::icon(IconName::TriangleAlert, 17.0, p.danger)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .text_size(px(typography::CONFIRM_TITLE))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(SharedString::from(request.title.clone())),
                            )
                            .children(request.message.clone().map(|message| {
                                div()
                                    .text_size(px(12.0))
                                    .text_color(p.muted.to_hsla())
                                    .child(SharedString::from(message))
                            })),
                    ),
            )
            .child(
                DialogFooter::new(&p)
                    .child(
                        Button::new("confirm-cancel")
                            .px(px(14.0))
                            .label(SharedString::from(request.cancel_label.clone()))
                            .cursor_pointer()
                            .on_click(move |_, window, cx| {
                                resolve(&cancel_id, ConfirmOutcome::Cancelled, window, cx);
                            }),
                    )
                    .child(if request.danger {
                        // `.danger-button` (`confirm-dialog.css`): danger text, 45% tinted
                        // border and a 10% (18% on hover) danger fill.
                        let (text, border, fill, hover) = (
                            p.danger.to_hsla(),
                            p.danger.mix(p.line_strong, 45.0).to_hsla(),
                            p.danger.mix(p.bg, 10.0).to_hsla(),
                            p.danger.mix(p.bg, 18.0).to_hsla(),
                        );
                        div()
                            .id("confirm-ok")
                            .flex()
                            .items_center()
                            .justify_center()
                            .h(px(30.0))
                            .px(px(14.0))
                            .rounded(px(radii::BUTTON))
                            .border_1()
                            .border_color(border)
                            .bg(fill)
                            .text_color(text)
                            .text_size(px(typography::BASE))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .child(SharedString::from(request.confirm_label.clone()))
                            .on_click(move |_, window, cx| {
                                resolve(&ok_id, ConfirmOutcome::Confirmed, window, cx);
                            })
                            .into_any_element()
                    } else {
                        Button::new("confirm-ok")
                            .px(px(14.0))
                            .label(SharedString::from(request.confirm_label.clone()))
                            .cursor_pointer()
                            .primary()
                            .on_click(move |_, window, cx| {
                                resolve(&ok_id, ConfirmOutcome::Confirmed, window, cx);
                            })
                            .into_any_element()
                    }),
            );
        Some(
            div()
                .absolute()
                .inset_0()
                .track_focus(&self.focus)
                .on_key_down(cx.listener(move |_, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.modifiers.modified() {
                        return;
                    }
                    match event.keystroke.key.as_str() {
                        "escape" => resolve(&key_id, ConfirmOutcome::Cancelled, window, cx),
                        "enter" => resolve(&key_id, ConfirmOutcome::Confirmed, window, cx),
                        _ => return,
                    }
                    cx.stop_propagation();
                }))
                .child(self.present_dialog(
                    dialog,
                    None,
                    move |_, window, cx| {
                        resolve(&backdrop_id, ConfirmOutcome::Cancelled, window, cx);
                    },
                    cx,
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn builder_defaults_match_confirm_options() {
        let req = ConfirmRequest::new("Delete folder?", "Delete")
            .message("Its rules and folders move up one level.")
            .danger();
        assert_eq!(req.cancel_label, "Cancel");
        assert!(req.danger);
        assert_eq!(
            req.message.as_deref(),
            Some("Its rules and folders move up one level.")
        );
        assert_eq!(
            ConfirmRequest::new("t", "Ok")
                .cancel_label("Keep")
                .cancel_label,
            "Keep"
        );
    }

    #[test]
    fn queue_lifecycle_runs_each_callback_once_in_order() {
        let log: Rc<RefCell<Vec<(u8, bool)>>> = Rc::default();
        let mut queue: ConfirmQueue<Box<dyn FnOnce(bool)>> = ConfirmQueue::default();
        let (l1, l2) = (log.clone(), log.clone());
        let a = queue.push(
            ConfirmRequest::new("A", "Ok"),
            Box::new(move |ok| l1.borrow_mut().push((1, ok))),
        );
        let b = queue.push(
            ConfirmRequest::new("B", "Ok"),
            Box::new(move |ok| l2.borrow_mut().push((2, ok))),
        );
        assert_ne!(a, b);
        assert_eq!(queue.front_id(), Some(a.as_str()));
        assert_eq!(queue.get(&b).unwrap().title, "B");
        (queue.take(&a).unwrap())(false);
        assert!(queue.take(&a).is_none(), "resolved once");
        assert_eq!(queue.front_id(), Some(b.as_str()));
        (queue.take(&b).unwrap())(true);
        assert!(queue.is_empty());
        assert_eq!(*log.borrow(), vec![(1, false), (2, true)]);
    }
}
