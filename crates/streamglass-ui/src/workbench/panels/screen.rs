//! Screen section: the device's screen live inside Streamglass. Pictures are fetched a few times
//! a second; a click is a tap, a drag is a swipe, and the buttons and the text box send keys
//! and typing. The decisions (where a click lands, tap or swipe, pacing, wording) live in
//! [`crate::workbench::screen_plan`].
//!
//! The design follows T3 Code's live device view (MIT, github.com/pingdotgg/t3code): a framed
//! live picture with Home, Back, Recents and rotate controls beside it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    MouseButton, ObjectFit, ParentElement as _, Render, SharedString, Styled as _,
    StyledImage as _, Window, canvas, div, img,
};
use streamglass_platform::device_control::{
    Capability, DeviceAction, DeviceKey, DeviceSummary, InputCommand, InputSupport,
};
use streamglass_platform::tooling::Tool;

use super::{Gate, SectionPanel, Throttle, Ticker, fetch, gate, gated_page, scroll_page};
use crate::components::signal::{self, SignalButton};
use crate::shell::ShellSection;
use crate::theme::{
    ActiveStreamglassTheme, PlatformAccent, StreamglassPalette, layout, radii, space, typography,
};
use crate::workbench::device_control;
use crate::workbench::picture::{self, Picture};
use crate::workbench::screen_plan::{
    Frame, LiveStatus, classify_gesture, fit_picture, next_frame_delay, screen_keys,
};
use crate::workbench::tools_card::ToolsCard;
use crate::zoom::px;

/// Largest box the picture is fitted into, in layout pixels.
const SCREEN_BOX: (f32, f32) = (340., 640.);

struct Press {
    at: (f32, f32),
    since: Instant,
}

pub struct ScreenPanel {
    device: Option<String>,
    picture: Option<Picture>,
    reading: bool,
    failures: u32,
    last_error: Option<String>,
    reads: Throttle,
    ticker: Ticker,
    support: Option<InputSupport>,
    asked_support: Option<String>,
    input_error: Option<String>,
    text: Entity<InputState>,
    tools: Entity<ToolsCard>,
    bounds: Rc<Cell<Option<Frame>>>,
    press: Rc<RefCell<Option<Press>>>,
}

impl ScreenPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            device: None,
            picture: None,
            reading: false,
            failures: 0,
            last_error: None,
            reads: Throttle::default(),
            ticker: Ticker::default(),
            support: None,
            asked_support: None,
            input_error: None,
            text: cx
                .new(|cx| InputState::new(window, cx).placeholder("Text to type on the device")),
            tools: cx.new(|_| ToolsCard::new(Vec::new())),
            bounds: Rc::new(Cell::new(None)),
            press: Rc::new(RefCell::new(None)),
        }
    }

    fn reset_for(&mut self, device: &DeviceSummary, cx: &mut App) {
        if self.device.as_deref() == Some(device.id.as_str()) {
            return;
        }
        self.device = Some(device.id.clone());
        self.failures = 0;
        self.last_error = None;
        self.support = None;
        self.asked_support = None;
        self.input_error = None;
        self.reads.reset();
        if let Some(old) = self.picture.take() {
            cx.drop_image(old.image, None);
        }
    }

    fn read_picture(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.device.clone() else {
            return;
        };
        if self.reading {
            return;
        }
        self.reading = true;
        let device = id.clone();
        fetch(
            cx,
            move |bridge| picture::load(&bridge.device_frame(device)?),
            move |this, result, cx| {
                this.reading = false;
                if this.device.as_deref() != Some(id.as_str()) {
                    return;
                }
                match result {
                    Ok((width, height, pixels)) => {
                        this.failures = 0;
                        this.last_error = None;
                        if let Some(next) = Picture::from_pixels(width, height, pixels)
                            && let Some(old) = this.picture.replace(next)
                        {
                            cx.drop_image(old.image, None);
                        }
                    }
                    Err(error) => {
                        this.failures += 1;
                        this.last_error = Some(crate::workbench::plain_words::plain_error(
                            &error.to_string(),
                        ));
                    }
                }
            },
        );
    }

    fn ask_support(&mut self, device: &DeviceSummary, cx: &mut Context<Self>) {
        if self.asked_support.as_deref() == Some(device.id.as_str()) {
            return;
        }
        self.asked_support = Some(device.id.clone());
        if !device.supports(Capability::Input) {
            self.support = Some(InputSupport::ViewOnly {
                reason: "This kind of device can only be watched.".into(),
            });
            return;
        }
        let id = device.id.clone();
        let asked = id.clone();
        fetch(
            cx,
            move |bridge| bridge.device_input_support(id),
            move |this, result, _| {
                if this.device.as_deref() != Some(asked.as_str()) {
                    return;
                }
                this.support = Some(result.unwrap_or_else(|error| InputSupport::ViewOnly {
                    reason: crate::workbench::plain_words::plain_error(&error.to_string()),
                }));
            },
        );
    }

    fn can_touch(&self) -> bool {
        self.support.as_ref().is_some_and(InputSupport::is_ready)
    }

    fn send(&mut self, command: InputCommand, cx: &mut Context<Self>) {
        let Some(id) = self.device.clone() else {
            return;
        };
        if !self.can_touch() {
            return;
        }
        let asked = id.clone();
        fetch(
            cx,
            move |bridge| bridge.device_input(id, command),
            move |this, result, _| {
                if this.device.as_deref() != Some(asked.as_str()) {
                    return;
                }
                this.input_error = result
                    .err()
                    .map(|e| crate::workbench::plain_words::plain_error(&e.to_string()));
                this.reads.reset();
            },
        );
    }

    fn press_key(&mut self, key: DeviceKey, cx: &mut Context<Self>) {
        self.send(InputCommand::Press { key }, cx);
    }

    fn send_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.text.read(cx).value().to_string();
        if text.is_empty() {
            return;
        }
        self.text
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.send(InputCommand::Type { text }, cx);
    }

    fn render_picture_area(
        &self,
        status: &LiveStatus,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let area = |content: AnyElement, width: f32, height: f32| {
            div()
                .flex_none()
                .w(px(width))
                .h(px(height))
                .rounded(px(radii::CARD))
                .overflow_hidden()
                .bg(palette.raised.to_hsla())
                .border_1()
                .border_color(palette.line.to_hsla())
                .flex()
                .items_center()
                .justify_center()
                .child(content)
                .into_any_element()
        };
        if let LiveStatus::Struggling { reason } = status {
            return area(
                div()
                    .p(px(layout::CARD_PAD))
                    .text_size(px(typography::LABEL))
                    .text_color(palette.text_secondary.to_hsla())
                    .child(SharedString::from(reason.clone()))
                    .into_any_element(),
                SCREEN_BOX.0,
                SCREEN_BOX.1 / 2.,
            );
        }
        let Some(picture) = &self.picture else {
            return area(
                div()
                    .text_size(px(typography::LABEL))
                    .text_color(palette.muted.to_hsla())
                    .child("Connecting to the screen")
                    .into_any_element(),
                SCREEN_BOX.0,
                SCREEN_BOX.1,
            );
        };
        let fitted = fit_picture(
            Frame::new(0., 0., SCREEN_BOX.0, SCREEN_BOX.1),
            picture.size(),
        )
        .unwrap_or(Frame::new(0., 0., SCREEN_BOX.0, SCREEN_BOX.1));
        let touch = self.can_touch();
        let weak = cx.entity().downgrade();
        let bounds = self.bounds.clone();
        let down_press = self.press.clone();
        let up_press = self.press.clone();
        let up_bounds = self.bounds.clone();
        let screen = div()
            .id("screen-picture")
            .relative()
            .flex_none()
            .w(px(fitted.width))
            .h(px(fitted.height))
            .rounded(px(radii::CARD))
            .overflow_hidden()
            .border_1()
            .border_color(accent.accent.to_hsla())
            .when(touch, |el| el.cursor_pointer())
            .child(
                img(picture.image.clone())
                    .size_full()
                    .object_fit(ObjectFit::Fill),
            )
            .child(
                canvas(
                    move |frame, _, _| {
                        bounds.set(Some(Frame::new(
                            f32::from(frame.origin.x),
                            f32::from(frame.origin.y),
                            f32::from(frame.size.width),
                            f32::from(frame.size.height),
                        )));
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .on_mouse_down(MouseButton::Left, move |event, _, _| {
                *down_press.borrow_mut() = Some(Press {
                    at: (f32::from(event.position.x), f32::from(event.position.y)),
                    since: Instant::now(),
                });
            })
            .on_mouse_up(MouseButton::Left, move |event, _, cx| {
                let Some(press) = up_press.borrow_mut().take() else {
                    return;
                };
                let Some(frame) = up_bounds.get() else {
                    return;
                };
                let up = (f32::from(event.position.x), f32::from(event.position.y));
                if let Some(command) = classify_gesture(frame, press.at, up, press.since.elapsed())
                {
                    let _ = weak.update(cx, |this, cx| this.send(command, cx));
                }
            });
        div()
            .flex_none()
            .flex()
            .justify_center()
            .w(px(SCREEN_BOX.0))
            .child(screen)
            .into_any_element()
    }

    fn render_controls(
        &self,
        device: &DeviceSummary,
        status: &LiveStatus,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let touch = self.can_touch();
        let tone = match status {
            LiveStatus::Live => accent.accent,
            LiveStatus::Starting => palette.muted,
            LiveStatus::Struggling { .. } => palette.danger,
        };
        let keys = screen_keys(device.kind).into_iter().map(|k| {
            let weak = cx.entity().downgrade();
            SignalButton::new(SharedString::from(format!("screen-key-{:?}", k.key)))
                .label(k.key.label())
                .icon(k.icon)
                .tool()
                .enabled(touch)
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.press_key(k.key, cx));
                })
                .into_any_element()
        });
        let weak = cx.entity().downgrade();
        let send = SignalButton::new("screen-send-text")
            .label("Type it")
            .icon(IconName::Send)
            .primary()
            .accent(*accent)
            .enabled(touch)
            .on_click(move |_, window, cx| {
                let _ = weak.update(cx, |this, cx| this.send_text(window, cx));
            });
        let mut card = signal::card(palette)
            .flex_1()
            .min_w(px(layout::CARD_MIN_WIDTH))
            .child(signal::card_header(
                IconName::Smartphone,
                "Controls",
                None,
                Some(signal::status_chip(status.label(), tone, palette).into_any_element()),
                accent,
                palette,
            ));
        card = card
            .child(signal::group(
                "Buttons",
                accent,
                palette,
                signal::wrap_row().children(keys),
            ))
            .child(signal::group(
                "Type on the device",
                accent,
                palette,
                div()
                    .w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(space::MD))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(layout::FIELD_MIN_WIDTH))
                            .child(signal::text_field(&self.text)),
                    )
                    .child(send),
            ));
        let note = match (&self.support, &self.input_error) {
            (_, Some(error)) => Some(error.clone()),
            (Some(InputSupport::ViewOnly { reason }), _) => Some(reason.clone()),
            _ => None,
        };
        let _ = window;
        if let Some(note) = note {
            card = card.child(
                div()
                    .text_size(px(typography::LABEL))
                    .text_color(palette.text_secondary.to_hsla())
                    .child(SharedString::from(note)),
            );
        } else if touch {
            card = card.child(
                div()
                    .text_size(px(typography::LABEL))
                    .text_color(palette.text_secondary.to_hsla())
                    .child("Click the screen to tap. Drag to swipe."),
            );
        }
        card.into_any_element()
    }
}

impl SectionPanel for ScreenPanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        _: &PlatformAccent,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(id) = self.device.clone() else {
            return Vec::new();
        };
        vec![
            SignalButton::new("screen-tool-screenshot")
                .label("Take screenshot")
                .icon(IconName::Camera)
                .tool()
                .on_click(move |_, _, cx| {
                    device_control::perform(id.clone(), DeviceAction::Screenshot, cx);
                })
                .into_any_element(),
        ]
    }
}

impl Render for ScreenPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let access = gate(
            ShellSection::Screen,
            Capability::Mirror,
            &palette,
            &accent,
            cx,
        );
        let device = match &access {
            Gate::Ready(device) => Some(device.clone()),
            Gate::Blocked(_) => None,
        };
        let Some(device) = device else {
            self.device = None;
            return scroll_page("screen-page", &palette)
                .child(gated_page(
                    ShellSection::Screen,
                    None,
                    Vec::new(),
                    access,
                    |_| Vec::new(),
                    &palette,
                ))
                .into_any_element();
        };
        self.reset_for(&device, cx);
        let apple = device.kind == streamglass_platform::device_control::DeviceKind::IosSimulator;
        let view_only = matches!(self.support, Some(InputSupport::ViewOnly { .. }));
        self.tools.update(cx, |t, cx| {
            t.set_wanted(
                if apple && view_only {
                    vec![Tool::Idb]
                } else {
                    Vec::new()
                },
                cx,
            );
            if apple && view_only {
                t.ensure_checked(cx);
            }
        });
        if view_only && self.tools.read(cx).is_ready(Tool::Idb) {
            self.asked_support = None;
        }
        self.ask_support(&device, cx);
        let tools_needed = self.tools.read(cx).visible();
        let delay = next_frame_delay(std::time::Duration::ZERO, self.failures);
        if self.reads.due(delay) {
            self.read_picture(cx);
        }
        self.ticker.schedule(ShellSection::Screen, delay, cx);

        let status = LiveStatus::of(
            self.picture.is_some(),
            self.failures,
            self.last_error.as_deref(),
        );
        let screen_card = signal::card(&palette)
            .flex_none()
            .w(px(SCREEN_BOX.0 + 2. * layout::CARD_PAD))
            .child(self.render_picture_area(&status, &accent, &palette, cx));
        let controls = self.render_controls(&device, &status, &accent, &palette, window, cx);
        scroll_page("screen-page", &palette)
            .child(
                signal::page()
                    .child(signal::page_header(
                        ShellSection::Screen.label(),
                        Some(ShellSection::Screen.summary().into()),
                        Vec::new(),
                        &palette,
                    ))
                    .when(tools_needed, |el| el.child(self.tools.clone()))
                    .child(signal::card_grid().child(screen_card).child(controls)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::SCREEN_BOX;
    use crate::workbench::screen_plan::{Frame, fit_picture};

    #[test]
    fn a_phone_in_either_direction_fits_the_screen_box() {
        let bounds = Frame::new(0., 0., SCREEN_BOX.0, SCREEN_BOX.1);
        for size in [(1080, 2400), (2400, 1080), (1206, 2622)] {
            let fitted = fit_picture(bounds, size).unwrap();
            assert!(fitted.width <= SCREEN_BOX.0 + 0.01);
            assert!(fitted.height <= SCREEN_BOX.1 + 0.01);
        }
    }
}
