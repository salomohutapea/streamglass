//! Safe window closing and the dialog / window footer frames.
//!
//! # Closing windows
//!
//! [`close_window`] is called from `on_click` / `on_action` listeners. Those run *inside* a
//! window update, so `handle.update(cx, …)` on the same window fails (the window is already
//! leased) and the old implementation silently dropped the close. It now defers the update to the
//! end of the current effect cycle, where the window is no longer borrowed. Code that already
//! holds the `&mut Window` should use [`close_current_window`].
//!
//! # `Window::open_alert_dialog`
//!
//! Verified against `gpui-component 0.12.0` / `gpui-base 0.12.0` source: alert dialogs work
//! inside `gpui_kit::base::Root` (the root `gpui_kit::open_window` installs), because
//! `gpui_kit::init` registers the dialog `WindowState` plugin. Cancel and OK buttons dispatch
//! `Cancel` / `Confirm` from their own focus anchor, so they do not depend on what holds focus;
//! `on_ok` / `on_cancel` returning `true` closes the dialog, `false` vetoes it. The dialog layer
//! `occlude()`s everything beneath it, so nothing behind a modal is clickable (and, on macOS, the
//! backdrop's `WindowControlArea::Drag` is a no-op, so a window cannot be dragged while a modal is
//! open). The only way a Cancel/OK press is "lost" is user code *inside* the callback that closes
//! a window through a stale handle; use [`close_window`] / `window.remove_window()` there.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, ClickEvent, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement, RenderOnce, SharedString, Styled, Window, div,
};

use super::primitives::{icon, menu_shadow, muted};
use super::window_header::prevent_window_drag;
use crate::theme::{Color, StreamglassPalette, radii, typography};

/// Close the window behind `handle`.
///
/// Safe to call from `on_click` / `on_action` listeners of that same window: the removal is
/// deferred until the window is no longer borrowed, so it is never dropped silently.
pub fn close_window(handle: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
    });
}

/// Close the window currently being updated (use when `&mut Window` is in hand).
pub fn close_current_window(window: &mut Window, _cx: &mut App) {
    window.remove_window();
}

fn footer_button(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Button {
    Button::new(id.into())
        .label(label.into())
        .px(px(14.0))
        .cursor_pointer()
}

/// Secondary footer button (`Cancel`, `Close`, …): 14px padding, pointer cursor.
#[must_use]
pub fn secondary_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    footer_button(id, label).on_click(on_click)
}

/// `Cancel` button.
#[must_use]
pub fn cancel_button(
    id: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    secondary_button(id, "Cancel", on_click)
}

/// `Close` button (or any custom close label such as `Close tools`).
#[must_use]
pub fn close_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    secondary_button(id, label, on_click)
}

/// Primary footer button; a disabled one drops its pointer cursor and its click handler.
#[must_use]
pub fn primary_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    let button = Button::new(id.into())
        .primary()
        .px(px(14.0))
        .label(label.into())
        .disabled(disabled);
    if disabled {
        button
    } else {
        button.cursor_pointer().on_click(on_click)
    }
}

/// `Done` button (primary).
#[must_use]
pub fn done_button(
    id: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    primary_button(id, "Done", false, on_click)
}

macro_rules! impl_children {
    ($name:ident) => {
        impl ParentElement for $name {
            fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
                self.children.extend(elements);
            }
        }
    };
}

/// `editor-window-footer` / `.window-footer`: a bottom strip on `--sidebar` with right-aligned
/// actions, used by every utility and editor window.
#[derive(IntoElement)]
pub struct WindowFooter {
    palette: StreamglassPalette,
    children: Vec<AnyElement>,
    leading: Option<AnyElement>,
}

impl WindowFooter {
    /// Creates an empty window footer using `palette`.
    #[must_use]
    pub fn new(palette: &StreamglassPalette) -> Self {
        Self {
            palette: *palette,
            children: Vec::new(),
            leading: None,
        }
    }

    /// Left-aligned content (status text, a destructive action).
    #[must_use]
    pub fn leading(mut self, element: impl IntoElement) -> Self {
        self.leading = Some(element.into_any_element());
        self
    }
}

impl_children!(WindowFooter);

impl RenderOnce for WindowFooter {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        let has_leading = self.leading.is_some();
        prevent_window_drag(
            div()
                .id("window-footer")
                .flex_none()
                .flex()
                .items_center()
                .when(!has_leading, |d| d.justify_end())
                .when(has_leading, |d| d.justify_between())
                .gap(px(8.0))
                .px(px(16.0))
                .py(px(10.0))
                .border_t_1()
                .border_color(palette.line.to_hsla())
                .bg(palette.sidebar.to_hsla())
                .children(self.leading)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .children(self.children),
                ),
        )
    }
}

/// Dialog surface (`confirm-dialog.css`): 12px radius, border, panel fill, menu shadow. The dialog
/// swallows pointer events so nothing behind it reacts.
#[derive(IntoElement)]
pub struct DialogFrame {
    palette: StreamglassPalette,
    width: f32,
    children: Vec<AnyElement>,
}

impl DialogFrame {
    /// Creates a dialog surface of the given pixel `width`.
    #[must_use]
    pub fn new(width: f32, palette: &StreamglassPalette) -> Self {
        Self {
            palette: *palette,
            width,
            children: Vec::new(),
        }
    }
}

impl_children!(DialogFrame);

impl RenderOnce for DialogFrame {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        div()
            .id("dialog-frame")
            .occlude()
            .w(px(self.width))
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(radii::DIALOG))
            .border_1()
            .border_color(palette.line_strong.to_hsla())
            .bg(palette.panel.to_hsla())
            .text_color(palette.text.to_hsla())
            .shadow(menu_shadow(Color {
                r: 0,
                g: 0,
                b: 0,
                a: 0x66,
            }))
            .children(self.children)
    }
}

/// Dialog header: optional glyph, a 13px/600 title and an optional 12px muted message.
#[derive(IntoElement)]
pub struct DialogHeader {
    palette: StreamglassPalette,
    title: SharedString,
    message: Option<SharedString>,
    glyph: Option<(IconName, Color)>,
}

impl DialogHeader {
    /// Creates a dialog header with `title`.
    #[must_use]
    pub fn new(title: impl Into<SharedString>, palette: &StreamglassPalette) -> Self {
        Self {
            palette: *palette,
            title: title.into(),
            message: None,
            glyph: None,
        }
    }

    /// Sets the muted subtitle message below the title.
    #[must_use]
    pub fn message(mut self, message: impl Into<SharedString>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// Sets the leading icon glyph and color.
    #[must_use]
    pub fn glyph(mut self, glyph: IconName, tone: Color) -> Self {
        self.glyph = Some((glyph, tone));
        self
    }
}

impl RenderOnce for DialogHeader {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        div()
            .flex()
            .items_start()
            .gap(px(10.0))
            .px(px(16.0))
            .pt(px(16.0))
            .pb(px(12.0))
            .children(
                self.glyph.map(|(name, tone)| {
                    div().pt(px(1.0)).flex_none().child(icon(name, 18.0, tone))
                }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .min_w(px(0.0))
                    .child(
                        div()
                            .text_size(px(typography::CONFIRM_TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(self.title),
                    )
                    .children(self.message.map(|m| muted(m, &palette).text_size(px(12.0)))),
            )
    }
}

/// Dialog footer: right-aligned actions on `--sidebar` under a hairline.
#[derive(IntoElement)]
pub struct DialogFooter {
    palette: StreamglassPalette,
    children: Vec<AnyElement>,
}

impl DialogFooter {
    /// Creates an empty dialog footer using `palette`.
    #[must_use]
    pub fn new(palette: &StreamglassPalette) -> Self {
        Self {
            palette: *palette,
            children: Vec::new(),
        }
    }
}

impl_children!(DialogFooter);

impl RenderOnce for DialogFooter {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let palette = self.palette;
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_end()
            .gap(px(8.0))
            .px(px(14.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.sidebar.to_hsla())
            .children(self.children)
    }
}

/// Convenience: a complete confirm dialog body (frame + header + Cancel/confirm footer).
#[must_use]
pub fn confirm_dialog_body(
    title: impl Into<SharedString>,
    message: Option<SharedString>,
    confirm: Button,
    on_cancel: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    palette: &StreamglassPalette,
) -> DialogFrame {
    let mut header = DialogHeader::new(title, palette);
    if let Some(message) = message {
        header = header.message(message);
    }
    DialogFrame::new(400.0, palette).child(header).child(
        DialogFooter::new(palette)
            .child(cancel_button("dialog-cancel", on_cancel))
            .child(confirm),
    )
}
