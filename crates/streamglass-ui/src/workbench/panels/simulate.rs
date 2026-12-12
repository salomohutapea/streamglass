//! Simulate section: pretend the phone is somewhere else, on a slower network, or set up for
//! larger text and higher contrast. Each card only shows what the device in view can do.

use gpui_kit::assets::IconName;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Entity, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, Subscription, Window, div,
};
use streamglass_core::TrafficRulesConfig;
use streamglass_platform::device_control::{
    Capability, ContentSize, Coordinate, DeviceAction, DeviceSummary, EmulatorNetwork,
};

use super::{SectionPanel, fetch, scroll_page};
use crate::components::signal::{self, Segment, SignalButton};
use crate::shell::ShellSection;
use crate::state::StoreEvent;
use crate::theme::{
    ActiveStreamglassTheme, PlatformAccent, StreamglassPalette, layout, space, typography,
};
use crate::windows::traffic_tools::{PRESETS, apply_preset, matching_preset};
use crate::workbench::device_control;
use crate::workbench::plan::{self, SimulateCard, SimulateFacts};
use crate::zoom::px;

/// Well-known places to jump to.
const PLACES: [(&str, f64, f64); 5] = [
    ("Jakarta", -6.175_392, 106.827_153),
    ("Singapore", 1.283_333, 103.860_000),
    ("Tokyo", 35.681_236, 139.767_125),
    ("London", 51.507_351, -0.127_758),
    ("San Francisco", 37.787_994, -122.407_437),
];

/// Short drives for testing maps and tracking.
const ROUTES: [(&str, &[(f64, f64)]); 2] = [
    (
        "Central Jakarta loop",
        &[
            (-6.175_392, 106.827_153),
            (-6.182_500, 106.823_000),
            (-6.195_000, 106.823_000),
            (-6.193_000, 106.830_000),
            (-6.181_000, 106.832_000),
            (-6.175_392, 106.827_153),
        ],
    ),
    (
        "San Francisco waterfront",
        &[
            (37.795_490, -122.393_420),
            (37.799_900, -122.398_100),
            (37.806_700, -122.405_500),
            (37.808_000, -122.417_700),
        ],
    ),
];

/// Walking, city and highway speeds.
const SPEEDS: [(&str, f64); 3] = [("Walking", 5.), ("City", 40.), ("Highway", 90.)];

pub struct SimulatePanel {
    latitude: Entity<InputState>,
    longitude: Entity<InputState>,
    speed: usize,
    tools: Option<TrafficRulesConfig>,
    tools_error: Option<String>,
    saving: bool,
    airplane: Option<bool>,
    contrast: Option<bool>,
    text_size: Option<ContentSize>,
    emulator_network: Option<EmulatorNetwork>,
    last_device: Option<String>,
    tools_revision: Option<u64>,
    _subscriptions: Vec<Subscription>,
}

impl SimulatePanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let latitude =
            cx.new(|cx| InputState::new(window, cx).placeholder("Latitude, e.g. -6.1754"));
        let longitude =
            cx.new(|cx| InputState::new(window, cx).placeholder("Longitude, e.g. 106.8272"));
        let mut subscriptions = vec![cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
            if matches!(event, StoreEvent::Changed) {
                cx.notify();
            }
        })];
        for input in [&latitude, &longitude] {
            subscriptions.push(cx.subscribe(input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.set_custom_location(cx);
                }
            }));
        }
        Self {
            latitude,
            longitude,
            speed: 1,
            tools: None,
            tools_error: None,
            saving: false,
            airplane: None,
            contrast: None,
            text_size: None,
            emulator_network: None,
            last_device: None,
            tools_revision: None,
            _subscriptions: subscriptions,
        }
    }

    fn load_tools(&mut self, cx: &mut Context<Self>) {
        self.tools_revision = Some(crate::store(cx).read(cx).snapshot.traffic_tools_revision);
        fetch(
            cx,
            |bridge| bridge.get_traffic_tools(),
            |this, result, _| match result {
                Ok(config) => {
                    this.tools = Some(config);
                    this.tools_error = None;
                }
                Err(error) => {
                    this.tools_error = Some(crate::workbench::plain_words::plain_error(
                        &error.to_string(),
                    ))
                }
            },
        );
    }

    fn set_network_preset(&mut self, preset: &'static str, cx: &mut Context<Self>) {
        let Some(mut config) = self.tools.clone() else {
            return;
        };
        if !apply_preset(&mut config.network, preset) || self.saving {
            return;
        }
        let revision = crate::store(cx).read(cx).snapshot.traffic_tools_revision;
        self.saving = true;
        self.tools = Some(config.clone());
        fetch(
            cx,
            move |bridge| bridge.save_traffic_tools(config, revision),
            |this, result, cx| {
                this.saving = false;
                if let Err(error) = result {
                    this.tools_error = Some(crate::workbench::plain_words::plain_error(
                        &error.to_string(),
                    ));
                    this.load_tools(cx);
                }
            },
        );
    }

    fn run(&mut self, device: &DeviceSummary, action: DeviceAction, cx: &mut Context<Self>) {
        device_control::perform(device.id.clone(), action, cx);
    }

    fn set_custom_location(&mut self, cx: &mut Context<Self>) {
        let Some(device) = super::device_in_view(cx) else {
            return;
        };
        let parse = |input: &Entity<InputState>| {
            input
                .read(cx)
                .value()
                .trim()
                .replace(',', ".")
                .parse::<f64>()
                .ok()
        };
        match (parse(&self.latitude), parse(&self.longitude)) {
            (Some(latitude), Some(longitude))
                if (-90.0..=90.0).contains(&latitude) && (-180.0..=180.0).contains(&longitude) =>
            {
                self.run(
                    &device,
                    DeviceAction::SetLocation {
                        latitude,
                        longitude,
                    },
                    cx,
                );
            }
            _ => crate::workbench::common::update_store(cx, true, |s, _| {
                s.push_toast(
                    crate::bridge::Toast::new(
                        "Enter a latitude between -90 and 90 and a longitude between -180 and 180.",
                    ),
                    None,
                );
            }),
        }
    }

    /// Forget choices made for another device; the next device starts with its own settings.
    fn sync_device(&mut self, device: &DeviceSummary) {
        if self.last_device.as_deref() != Some(device.id.as_str()) {
            self.last_device = Some(device.id.clone());
            self.airplane = None;
            self.contrast = None;
            self.text_size = None;
            self.emulator_network = None;
        }
    }

    fn handler(
        &self,
        cx: &Context<Self>,
        apply: impl Fn(&mut Self, &DeviceSummary, &mut Context<Self>) + 'static,
    ) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
        let weak = cx.entity().downgrade();
        move |_, _, cx| {
            let _ = weak.update(cx, |this, cx| {
                if let Some(device) = super::device_in_view(cx) {
                    apply(this, &device, cx);
                    cx.notify();
                }
            });
        }
    }

    fn render_location(
        &self,
        device: &DeviceSummary,
        ready: bool,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let mut places = signal::wrap_row();
        for (ix, (name, latitude, longitude)) in PLACES.iter().enumerate() {
            let (latitude, longitude) = (*latitude, *longitude);
            places = places.child(
                SignalButton::new(SharedString::from(format!("simulate-place-{ix}")))
                    .label(*name)
                    .icon(IconName::MapPin)
                    .chip()
                    .enabled(ready)
                    .tooltip(format!("Put the device in {name}"))
                    .on_click(self.handler(cx, move |this, device, cx| {
                        this.run(
                            device,
                            DeviceAction::SetLocation {
                                latitude,
                                longitude,
                            },
                            cx,
                        );
                    })),
            );
        }
        let custom = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(space::SM))
            .child(
                div()
                    .flex_1()
                    .min_w(px(layout::FIELD_MIN_WIDTH))
                    .child(signal::text_field(&self.latitude)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(layout::FIELD_MIN_WIDTH))
                    .child(signal::text_field(&self.longitude)),
            )
            .child(
                SignalButton::new("simulate-set-location")
                    .label("Go there")
                    .icon(IconName::Navigation)
                    .primary()
                    .accent(*accent)
                    .enabled(ready)
                    .on_click(self.handler(cx, |this, _, cx| this.set_custom_location(cx))),
            );

        let mut card = signal::grid_card(palette)
            .child(signal::card_header(
                IconName::MapPin,
                "Location",
                Some("Make apps think the phone is somewhere else.".into()),
                Some(
                    SignalButton::new("simulate-clear-location")
                        .label("Use real location")
                        .icon(IconName::RotateCcw)
                        .enabled(ready)
                        .on_click(self.handler(cx, |this, device, cx| {
                            this.run(device, DeviceAction::ClearLocation, cx);
                        }))
                        .into_any_element(),
                ),
                accent,
                palette,
            ))
            .child(signal::group("Jump to", accent, palette, places))
            .child(signal::group("Exact spot", accent, palette, custom));

        if device.supports(Capability::LocationRoute) {
            let weak = cx.entity().downgrade();
            let speeds = signal::segmented(
                SPEEDS
                    .iter()
                    .enumerate()
                    .map(|(ix, (label, kmh))| {
                        let weak = weak.clone();
                        Segment::new(
                            SharedString::from(format!("simulate-speed-{ix}")),
                            format!("{label} · {kmh:.0} km/h"),
                            self.speed == ix,
                            move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.speed = ix;
                                    cx.notify();
                                });
                            },
                        )
                    })
                    .collect(),
                accent,
                palette,
            );
            let speed = SPEEDS[self.speed.min(SPEEDS.len() - 1)].1;
            let mut routes = div().flex().flex_col().gap(px(space::SM));
            for (ix, (name, points)) in ROUTES.iter().enumerate() {
                let waypoints: Vec<Coordinate> = points
                    .iter()
                    .map(|(latitude, longitude)| Coordinate {
                        latitude: *latitude,
                        longitude: *longitude,
                    })
                    .collect();
                routes = routes.child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(space::MD))
                        .child(crate::components::icon(
                            IconName::Route,
                            15.,
                            palette.text_secondary,
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(typography::LABEL))
                                .child(SharedString::from(*name)),
                        )
                        .child(
                            SignalButton::new(SharedString::from(format!("simulate-route-{ix}")))
                                .label("Drive")
                                .icon(IconName::Play)
                                .enabled(ready)
                                .tooltip(format!("Move along {name} at {speed:.0} km/h"))
                                .on_click(self.handler(cx, move |this, device, cx| {
                                    this.run(
                                        device,
                                        DeviceAction::StartRoute {
                                            waypoints: waypoints.clone(),
                                            speed_kmh: speed,
                                        },
                                        cx,
                                    );
                                })),
                        ),
                );
            }
            card = card.child(signal::group(
                "Move along a route",
                accent,
                palette,
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(space::LG))
                    .child(speeds)
                    .child(routes),
            ));
        }
        card.into_any_element()
    }

    fn render_proxy_network(
        &self,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> AnyElement {
        let card = signal::grid_card(palette).child(signal::card_header(
            IconName::Gauge,
            "Network speed",
            Some("Slows every request that goes through Streamglass, on every device.".into()),
            None,
            accent,
            palette,
        ));
        let Some(config) = &self.tools else {
            let text = self
                .tools_error
                .clone()
                .unwrap_or_else(|| "Reading the current speed".to_string());
            return card.child(muted(text, palette)).into_any_element();
        };
        let current = if config.network.enabled {
            matching_preset(&config.network)
        } else {
            Some("none")
        };
        let segments = PRESETS
            .iter()
            .map(|(id, label, ..)| {
                let id: &'static str = *id;
                let weak = cx.entity().downgrade();
                Segment::new(
                    SharedString::from(format!("simulate-net-{id}")),
                    *label,
                    current == Some(id),
                    move |_, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.set_network_preset(id, cx);
                            cx.notify();
                        });
                    },
                )
            })
            .collect();
        let note = match current {
            Some("none") => "Requests run at full speed.".to_string(),
            Some(_) => format!(
                "About {} ms extra wait, {} down and {} up.",
                config.network.delay_ms,
                kbps(config.network.download_kbps),
                kbps(config.network.upload_kbps)
            ),
            None => "Custom speed set in Network tools.".to_string(),
        };
        card.child(signal::segmented(segments, accent, palette))
            .child(muted(note, palette))
            .when_some(self.tools_error.clone(), |el, error| {
                el.child(muted(error, palette))
            })
            .into_any_element()
    }

    fn render_device_network(
        &self,
        device: &DeviceSummary,
        ready: bool,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let airplane = device.supports(Capability::AirplaneMode);
        let emulator = device.supports(Capability::EmulatorNetwork);
        if !airplane && !emulator {
            return None;
        }
        let mut card = signal::grid_card(palette).child(signal::card_header(
            IconName::Wifi,
            "Phone network",
            Some("Change the connection on the phone itself.".into()),
            None,
            accent,
            palette,
        ));
        if airplane {
            card = card.child(signal::switch_row(
                "simulate-airplane",
                "Airplane mode",
                Some("Turns off every connection, like on a flight.".into()),
                self.airplane.unwrap_or(false),
                ready,
                accent,
                palette,
                {
                    let weak = cx.entity().downgrade();
                    move |enabled, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            if let Some(device) = super::device_in_view(cx) {
                                this.airplane = Some(enabled);
                                this.run(&device, DeviceAction::SetAirplaneMode { enabled }, cx);
                                cx.notify();
                            }
                        });
                    }
                },
            ));
        }
        if emulator {
            let segments = EmulatorNetwork::ALL
                .iter()
                .map(|&network| {
                    Segment::new(
                        SharedString::from(format!("simulate-emu-{}", network.label())),
                        network.label(),
                        self.emulator_network == Some(network),
                        self.handler(cx, move |this, device, cx| {
                            this.emulator_network = Some(network);
                            this.run(device, DeviceAction::SetEmulatorNetwork { network }, cx);
                        }),
                    )
                })
                .collect();
            card = card.child(signal::group(
                "Emulator speed",
                accent,
                palette,
                signal::segmented(segments, accent, palette),
            ));
        }
        Some(card.into_any_element())
    }

    fn render_accessibility(
        &self,
        device: &DeviceSummary,
        ready: bool,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if !device.supports(Capability::Accessibility) {
            return None;
        }
        let weak = cx.entity().downgrade();
        let current = self.text_size;
        let size_menu = signal::picker(
            "simulate-text-size",
            current.map_or("Pick a size", ContentSize::label),
            Some(IconName::Type),
            cx,
        )
        .disabled(!ready)
        .dropdown_menu(move |mut menu, _, _| {
            for size in ContentSize::ALL {
                let weak = weak.clone();
                menu = menu.item(
                    PopupMenuItem::new(size.label())
                        .checked(current == Some(size))
                        .on_click(move |_, _, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                if let Some(device) = super::device_in_view(cx) {
                                    this.text_size = Some(size);
                                    this.run(&device, DeviceAction::SetContentSize { size }, cx);
                                    cx.notify();
                                }
                            });
                        }),
                );
            }
            menu
        });
        let contrast_weak = cx.entity().downgrade();
        Some(
            signal::grid_card(palette)
                .child(signal::card_header(
                    IconName::Accessibility,
                    "Accessibility",
                    Some("Check the app with bigger text and stronger contrast.".into()),
                    None,
                    accent,
                    palette,
                ))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(space::MD))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(120.))
                                .text_size(px(typography::BODY))
                                .child("Text size"),
                        )
                        .child(size_menu),
                )
                .child(signal::switch_row(
                    "simulate-contrast",
                    "Increase contrast",
                    Some("Darker text and clearer edges.".into()),
                    self.contrast.unwrap_or(false),
                    ready,
                    accent,
                    palette,
                    move |enabled, _, cx| {
                        let _ = contrast_weak.update(cx, |this, cx| {
                            if let Some(device) = super::device_in_view(cx) {
                                this.contrast = Some(enabled);
                                this.run(&device, DeviceAction::SetHighContrast { enabled }, cx);
                                cx.notify();
                            }
                        });
                    },
                ))
                .into_any_element(),
        )
    }
}

fn muted(text: impl Into<SharedString>, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .text_size(px(typography::LABEL))
        .text_color(palette.text_secondary.to_hsla())
        .child(text.into())
}

fn kbps(value: u64) -> String {
    if value >= 1000 {
        format!("{:.1} Mbps", value as f64 / 1000.)
    } else {
        format!("{value} kbps")
    }
}

impl SectionPanel for SimulatePanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        _: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(device) = super::device_in_view(cx) else {
            return Vec::new();
        };
        let ready = device.state.is_booted();
        let mut tools = Vec::new();
        if device.supports(Capability::Location) {
            tools.push(
                SignalButton::new("simulate-tool-location")
                    .label("Real location")
                    .icon(IconName::RotateCcw)
                    .tool()
                    .enabled(ready)
                    .tooltip("Stop pretending and use the real location")
                    .on_click(self.handler(cx, |this, device, cx| {
                        this.run(device, DeviceAction::ClearLocation, cx);
                    }))
                    .into_any_element(),
            );
        }
        tools.push(
            SignalButton::new("simulate-tool-speed")
                .label("Full speed")
                .icon(IconName::Gauge)
                .tool()
                .tooltip("Remove the network slowdown")
                .on_click(self.handler(cx, |this, _, cx| this.set_network_preset("none", cx)))
                .into_any_element(),
        );
        tools
    }
}

impl Render for SimulatePanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let revision = crate::store(cx).read(cx).snapshot.traffic_tools_revision;
        if self.tools_revision != Some(revision) && !self.saving {
            self.load_tools(cx);
        }
        let device = super::device_in_view(cx);
        if let Some(device) = &device {
            self.sync_device(device);
        }
        let mut network = Some(self.render_proxy_network(&accent, &palette, cx));
        let mut rows = Vec::new();
        let mut notice = None;
        match &device {
            Some(device) => {
                let busy = crate::store(cx)
                    .read(cx)
                    .device_action_running
                    .contains_key(&device.id);
                let facts = SimulateFacts::new(device.state.is_booted(), |c| device.supports(c));
                for row in plan::simulate_rows(facts) {
                    let mut grid = signal::card_grid();
                    for which in row {
                        let card = match which {
                            SimulateCard::Location => {
                                Some(self.render_location(device, !busy, &accent, &palette, cx))
                            }
                            SimulateCard::PhoneNetwork => {
                                self.render_device_network(device, !busy, &accent, &palette, cx)
                            }
                            SimulateCard::Accessibility => {
                                self.render_accessibility(device, !busy, &accent, &palette, cx)
                            }
                            SimulateCard::NetworkSpeed => network.take(),
                        };
                        grid = grid.children(card);
                    }
                    rows.push(grid);
                }
            }
            None => {
                if let super::Gate::Blocked(blocked) = super::gate(
                    ShellSection::Simulate,
                    Capability::Location,
                    &palette,
                    &accent,
                    cx,
                ) {
                    notice = Some(blocked);
                }
                rows.push(signal::card_grid().children(network.take()));
            }
        }
        scroll_page("simulate-page", &palette).child(
            signal::page()
                .child(signal::page_header(
                    ShellSection::Simulate.label(),
                    Some(ShellSection::Simulate.summary().into()),
                    Vec::new(),
                    &palette,
                ))
                .children(notice)
                .children(rows),
        )
    }
}
