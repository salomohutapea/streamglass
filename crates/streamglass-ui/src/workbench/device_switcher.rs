//! Device-first shell (preview): the title-bar device and app switcher. Picking a device or app
//! sets the window's context, which every section reads from the traffic filters.

use std::cell::Cell;
use std::rc::Rc;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Action as _, Anchor, AnyElement, App, Bounds, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseDownEvent, ParentElement as _, Pixels,
    Render, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription,
    WeakEntity, Window, anchored, canvas, deferred, div, point,
};

use super::common::{self, TooltipText as _, icon};
use super::device_control;
use super::sections::device_kind_icon;
use crate::actions::OpenConnectDevice;
use crate::components::{GlassSpec, fade_in, glass_capsule, prevent_window_drag};
use crate::shell::DeviceKind;
use crate::state::{AppStore, StoreEvent};
use crate::theme::{
    ActiveStreamglassTheme, Color, Platform, StreamglassPalette, alpha, metrics, motion, radii,
    space, typography,
};

const MENU_WIDTH: f32 = 280.0;
const LABEL_MAX_WIDTH: f32 = 168.0;
const LABEL_MAX_WIDTH_COMPACT: f32 = 96.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitcherMenu {
    Device,
    App,
}

pub struct DeviceSwitcher {
    store: Entity<AppStore>,
    open: Option<SwitcherMenu>,
    compact: bool,
    menu_focus: FocusHandle,
    restore_focus: Option<FocusHandle>,
    device_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    app_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    _subscription: Subscription,
}

impl DeviceSwitcher {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let subscription = cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
            if matches!(event, StoreEvent::Changed) {
                cx.notify();
            }
        });
        Self {
            store,
            open: None,
            compact: false,
            menu_focus: cx.focus_handle(),
            restore_focus: None,
            device_bounds: Rc::new(Cell::new(None)),
            app_bounds: Rc::new(Cell::new(None)),
            _subscription: subscription,
        }
    }

    /// Narrower labels for compact toolbars; set by the toolbar each render.
    pub fn set_compact(&mut self, compact: bool, cx: &mut Context<Self>) {
        if self.compact != compact {
            self.compact = compact;
            cx.notify();
        }
    }

    /// Open `menu`, or close it when it is already open.
    pub fn toggle(&mut self, menu: SwitcherMenu, window: &mut Window, cx: &mut Context<Self>) {
        if self.open == Some(menu) {
            self.close(Some(window), cx);
            return;
        }
        if !self.store.read(cx).device_shell_enabled() {
            return;
        }
        if self.open.is_none()
            && !self.menu_focus.is_focused(window)
            && let Some(focused) = window.focused(cx)
        {
            self.restore_focus = Some(focused);
        }
        self.open = Some(menu);
        self.menu_focus.focus(window, cx);
        // Simulators boot and apps install outside Streamglass, so read them again on open.
        match menu {
            SwitcherMenu::Device => device_control::refresh_catalog(cx),
            SwitcherMenu::App => {
                if let Some(device) = self.store.read(cx).filters.device.clone() {
                    device_control::refresh_device(device, cx);
                }
            }
        }
        cx.notify();
    }

    fn close(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.open = None;
        let restore = self.restore_focus.take();
        if let (Some(window), Some(prev)) = (window, restore)
            && self.menu_focus.is_focused(window)
        {
            prev.focus(window, cx);
        }
        cx.notify();
    }

    fn trigger(
        &self,
        id: &'static str,
        menu: SwitcherMenu,
        glyph: Option<IconName>,
        glyph_tint: Color,
        label: String,
        tooltip: &'static str,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Stateful<gpui_kit::Div> {
        let bounds = match menu {
            SwitcherMenu::Device => self.device_bounds.clone(),
            SwitcherMenu::App => self.app_bounds.clone(),
        };
        let open = self.open == Some(menu);
        let max_width = if self.compact {
            LABEL_MAX_WIDTH_COMPACT
        } else {
            LABEL_MAX_WIDTH
        };
        prevent_window_drag(div().id(id))
            .relative()
            .h(px(metrics::TOOL_BUTTON_HEIGHT))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(space::SM))
            .px(px(space::MD))
            .rounded_full()
            .cursor_pointer()
            .text_color(palette.text.to_hsla())
            .font_weight(FontWeight::MEDIUM)
            .when(open, |el| el.bg(palette.selection.opacity(0.6).to_hsla()))
            .hover(|s| s.bg(palette.hover.to_hsla()))
            .tooltip_text(tooltip)
            .on_click(cx.listener(move |this, _, window, cx| this.toggle(menu, window, cx)))
            .when_some(glyph, |el, glyph| {
                el.child(icon(glyph, metrics::ICON - 2., glyph_tint))
            })
            .child(
                div()
                    .max_w(px(max_width))
                    .truncate()
                    .child(SharedString::from(label)),
            )
            .child(icon(IconName::ChevronDown, 12., palette.muted))
            .child(
                canvas(move |b, _, _| bounds.set(Some(b)), |_, _, _, _| {})
                    .absolute()
                    .inset_0(),
            )
    }

    fn menu_row(
        id: SharedString,
        glyph: Option<IconName>,
        label: String,
        detail: Option<String>,
        checked: bool,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::MD))
            .py(px(space::SM))
            .rounded(px(radii::COLUMN_MENU_ITEM))
            .cursor_pointer()
            .hover(|s| s.bg(palette.hover.to_hsla()))
            .active(|s| s.bg(palette.selection.opacity(0.6).to_hsla()))
            .on_click(move |_, window, cx| on_click(window, cx))
            .child(
                div()
                    .flex_none()
                    .w(px(13.))
                    .when_some(glyph, |el, glyph| el.child(icon(glyph, 13., palette.text))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(SharedString::from(label)),
            )
            .when_some(detail, |el, detail| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(typography::FOOTER_CHIP))
                        .text_color(palette.muted.to_hsla())
                        .child(SharedString::from(detail)),
                )
            })
            .child(div().flex_none().w(px(13.)).when(checked, |el| {
                el.child(icon(IconName::Check, 13., palette.accent))
            }))
            .into_any_element()
    }

    fn device_rows(&self, palette: &StreamglassPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (current, devices) = {
            let s = self.store.read(cx);
            (s.filters.device.clone(), s.shell_device_choices())
        };
        let mut rows = vec![Self::menu_row(
            "shell-device-all".into(),
            Some(device_kind_icon(DeviceKind::AllDevices)),
            DeviceKind::AllDevices.label().to_string(),
            None,
            current.is_none(),
            palette,
            pick(cx.entity().downgrade(), |s| s.select_shell_device(None)),
        )];
        for choice in devices {
            let id = choice.id;
            let checked = current.as_deref() == Some(id.as_str());
            let glyph = device_kind_icon(DeviceKind::of(Some(id.as_str())));
            let row_id = SharedString::from(format!("shell-device-{id}"));
            let pick_id = id.clone();
            rows.push(Self::menu_row(
                row_id,
                Some(glyph),
                choice.name,
                choice.detail,
                checked,
                palette,
                pick(cx.entity().downgrade(), move |s| {
                    s.select_shell_device(Some(pick_id.clone()))
                }),
            ));
        }
        rows.push(separator(palette));
        rows.push(Self::menu_row(
            "shell-device-connect".into(),
            Some(IconName::Plus),
            "Connect a device…".to_string(),
            None,
            false,
            palette,
            {
                let entity = cx.entity().downgrade();
                move |window, cx| {
                    let _ = entity.update(cx, |this, cx| this.close(Some(window), cx));
                    window.dispatch_action(OpenConnectDevice.boxed_clone(), cx);
                }
            },
        ));
        rows
    }

    fn app_rows(&self, palette: &StreamglassPalette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (current, apps) = {
            let s = self.store.read(cx);
            (s.filters.application.clone(), s.shell_app_choices())
        };
        let mut rows = vec![Self::menu_row(
            "shell-app-all".into(),
            None,
            "All apps".to_string(),
            None,
            current.is_none(),
            palette,
            pick(cx.entity().downgrade(), |s| s.select_shell_app(None)),
        )];
        if apps.is_empty() {
            rows.push(
                div()
                    .px(px(space::MD))
                    .py(px(space::SM))
                    .text_color(palette.muted.opacity(alpha::DISABLED).to_hsla())
                    .child(SharedString::from("No apps from this device yet"))
                    .into_any_element(),
            );
        }
        for app in apps {
            let checked = current.as_deref() == Some(app.id.as_str());
            let row_id = SharedString::from(format!("shell-app-{}", app.id));
            let pick_id = app.id.clone();
            rows.push(Self::menu_row(
                row_id,
                None,
                app.name,
                app.detail,
                checked,
                palette,
                pick(cx.entity().downgrade(), move |s| {
                    s.select_shell_app(Some(pick_id.clone()))
                }),
            ));
        }
        rows
    }

    fn render_menu(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let menu = self.open?;
        let target = match menu {
            SwitcherMenu::Device => self.device_bounds.get(),
            SwitcherMenu::App => self.app_bounds.get(),
        }?;
        let rows = match menu {
            SwitcherMenu::Device => self.device_rows(palette, cx),
            SwitcherMenu::App => self.app_rows(palette, cx),
        };
        let panel = div()
            .id("shell-switcher-menu")
            .occlude()
            .track_focus(&self.menu_focus)
            .w(px(MENU_WIDTH))
            .max_h(px(420.))
            .overflow_y_scroll()
            .p(px(space::XS))
            .flex()
            .flex_col()
            .rounded(px(radii::POPUP_MENU))
            .border_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.to_hsla())
            .shadow(common::menu_shadow(palette.menu_shadow))
            .text_size(px(typography::CONTEXT_MENU))
            .text_color(palette.text.to_hsla())
            .on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                if !target.contains(&event.position) {
                    this.close(None, cx);
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !event.keystroke.modifiers.modified() && event.keystroke.key == "escape" {
                    this.close(Some(window), cx);
                    cx.stop_propagation();
                }
            }))
            .children(rows);
        Some(
            deferred(
                anchored()
                    .anchor(Anchor::TopLeft)
                    .attach(target, Anchor::BottomLeft)
                    .offset(point(px(0.), px(space::SM)))
                    .snap_to_window_with_margin(px(space::MD))
                    .child(fade_in(panel, "shell-switcher-menu-in", motion::MENU_IN_MS)),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

/// Click handler that closes the menu, then runs `apply` on the store.
fn pick(
    switcher: WeakEntity<DeviceSwitcher>,
    apply: impl Fn(&mut AppStore) + 'static,
) -> impl Fn(&mut Window, &mut App) + 'static {
    move |window, cx| {
        let _ = switcher.update(cx, |this, cx| this.close(Some(window), cx));
        common::update_store(cx, true, |s, _| apply(s));
    }
}

fn separator(palette: &StreamglassPalette) -> AnyElement {
    div()
        .my(px(space::XS))
        .h(px(1.))
        .bg(palette.line_subtle.to_hsla())
        .into_any_element()
}

impl Render for DeviceSwitcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (enabled, kind, device_label, app_label, platform) = {
            let s = self.store.read(cx);
            let kind = s.shell_device_kind();
            let device_label = s
                .filters
                .device
                .as_deref()
                .map_or_else(|| kind.label().to_string(), |id| s.shell_device_name(id));
            let app_label = s
                .filters
                .application
                .as_deref()
                .map_or_else(|| "All apps".to_string(), |id| s.shell_app_name(id));
            (
                s.device_shell_enabled(),
                kind,
                device_label,
                app_label,
                s.shell_platform(),
            )
        };
        if !enabled {
            self.open = None;
            return div().into_any_element();
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let device_tint = if platform == Platform::Neutral {
            palette.text_secondary
        } else {
            palette.platform(platform).accent
        };
        let device = self.trigger(
            "shell-device-trigger",
            SwitcherMenu::Device,
            Some(device_kind_icon(kind)),
            device_tint,
            device_label,
            "Switch device (⌃⌘D)",
            &palette,
            cx,
        );
        let app = self.trigger(
            "shell-app-trigger",
            SwitcherMenu::App,
            None,
            palette.text_secondary,
            app_label,
            "Switch app (⌃⌘A)",
            &palette,
            cx,
        );
        let capsule = glass_capsule(
            "tb-shell-switcher",
            GlassSpec::chrome_pill("tb", palette.raised, Some(palette.line_strong)),
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(space::XXS))
                .p(px(3.))
                .rounded_full()
                .child(device)
                .child(
                    div()
                        .flex_none()
                        .w(px(1.))
                        .h(px(16.))
                        .bg(palette.line.to_hsla()),
                )
                .child(app),
        );
        let menu = self.render_menu(&palette, cx);
        div()
            .flex_none()
            .child(capsule)
            .children(menu)
            .into_any_element()
    }
}
