//! Overview section: the device and app in view, the apps seen in traffic, and everyday
//! controls for devices Streamglass can drive (iOS simulators and Android).

use std::path::PathBuf;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::input::{InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, StatefulInteractiveElement as _, Styled as _,
    Subscription, Window, div,
};
use serde_json::{Value, json};
use streamglass_platform::device_control::{
    Appearance, Capability, DeviceAction, DeviceApp, DeviceMedia, DeviceState, DeviceSummary,
    MediaKind, PermissionChange, PermissionService,
};

use super::common::{self, TooltipText as _, icon};
use super::device_control;
use super::panels::SectionPanel;
use super::sections::device_kind_icon;
use crate::actions::OpenConnectDevice;
use crate::components::signal::{self, SignalButton};
use crate::shell::{DeviceKind, ShellSection};
use crate::state::{AppStore, ApplicationEntry, StoreEvent};
use crate::theme::{
    ActiveStreamglassTheme, Color, PlatformAccent, StreamglassPalette, layout, radii, space,
    typography,
};
use crate::workbench::plan::{self, OverviewCard, OverviewFacts};
use crate::workbench::tools_card::ToolsCard;
use crate::workbench::tools_plan;

/// Apps listed on the Overview before the rest is left to the Network section.
const OVERVIEW_APPS_MAX: usize = 8;

const DEFAULT_PUSH_TITLE: &str = "Streamglass";
const DEFAULT_PUSH_MESSAGE: &str = "This is a test notification.";

fn push_payload(title: &str, message: &str) -> Value {
    json!({"aps": {"alert": {"title": title, "body": message}, "sound": "default"}})
}

/// Everything the quick actions need about the device in view, copied out of the store.
struct ControlledDevice {
    summary: DeviceSummary,
    running: Option<&'static str>,
    apps: Vec<DeviceApp>,
    media: Vec<DeviceMedia>,
}

pub struct OverviewPanel {
    store: Entity<AppStore>,
    link: Entity<InputState>,
    push_title: Entity<InputState>,
    push_message: Entity<InputState>,
    /// Raw notification data, edited only while [`Self::push_advanced`] is on.
    push: Entity<TextareaState>,
    push_advanced: bool,
    /// Bundle id the app actions target; the app in view wins when it runs on the device.
    target_app: Option<String>,
    permission: PermissionService,
    /// Bundle id waiting for a second click on Clear app data.
    confirm_clear: Option<String>,
    /// Device and state whose apps and media were last read.
    loaded_for: Option<(String, DeviceState)>,
    tools: Entity<ToolsCard>,
    _subscriptions: Vec<Subscription>,
}

impl OverviewPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let link =
            cx.new(|cx| InputState::new(window, cx).placeholder("A web address or an app link"));
        let push_title = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Title")
                .default_value(DEFAULT_PUSH_TITLE)
        });
        let push_message = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Message")
                .default_value(DEFAULT_PUSH_MESSAGE)
        });
        let push = cx.new(|cx| TextareaState::new(window, cx).rows(5));
        let tools = cx.new(|_| ToolsCard::new(Vec::new()));
        let subscriptions = vec![
            cx.subscribe(&store, |_, _, event: &StoreEvent, cx| {
                if matches!(event, StoreEvent::Changed) {
                    cx.notify();
                }
            }),
            cx.subscribe(&link, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.open_link(cx);
                }
            }),
        ];
        device_control::refresh_catalog(cx);
        Self {
            store,
            link,
            push_title,
            push_message,
            push,
            push_advanced: false,
            target_app: None,
            permission: PermissionService::Photos,
            confirm_clear: None,
            loaded_for: None,
            tools,
            _subscriptions: subscriptions,
        }
    }

    fn controlled_device(&self, cx: &App) -> Option<ControlledDevice> {
        let s = self.store.read(cx);
        let summary = s.shell_catalog_device()?.clone();
        Some(ControlledDevice {
            running: s.device_action_running.get(&summary.id).copied(),
            apps: s
                .device_installed_apps
                .get(&summary.id)
                .cloned()
                .unwrap_or_default(),
            media: s.device_media.get(&summary.id).cloned().unwrap_or_default(),
            summary,
        })
    }

    /// The app actions' target: the app picked here, then the app in view, then the first app
    /// the user installed.
    fn target_bundle(&self, device: &ControlledDevice, cx: &App) -> Option<String> {
        let installed = |bundle: &str| device.apps.iter().any(|a| a.bundle_id == bundle);
        self.target_app
            .clone()
            .filter(|b| installed(b))
            .or_else(|| {
                self.store
                    .read(cx)
                    .shell_app_bundle_id()
                    .filter(|b| installed(b))
                    .map(str::to_string)
            })
            .or_else(|| {
                device
                    .apps
                    .iter()
                    .find(|a| a.user_installed)
                    .map(|a| a.bundle_id.clone())
            })
    }

    fn run(&mut self, action: DeviceAction, cx: &mut Context<Self>) {
        let Some(device) = self.store.read(cx).filters.device.clone() else {
            return;
        };
        self.confirm_clear = None;
        device_control::perform(device, action, cx);
        cx.notify();
    }

    fn open_link(&mut self, cx: &mut Context<Self>) {
        let url = self.link.read(cx).value().trim().to_string();
        if !url.is_empty() {
            self.run(DeviceAction::OpenUrl { url }, cx);
        }
    }

    fn send_push(&mut self, bundle_id: String, cx: &mut Context<Self>) {
        let payload = if self.push_advanced {
            let raw = self.push.read(cx).value().to_string();
            match serde_json::from_str::<Value>(&raw) {
                Ok(payload) => payload,
                Err(error) => {
                    return self.toast(
                        format!("The advanced notification data has a mistake: {error}"),
                        cx,
                    );
                }
            }
        } else {
            let title = self.push_title.read(cx).value().trim().to_string();
            let message = self.push_message.read(cx).value().trim().to_string();
            if title.is_empty() && message.is_empty() {
                return self.toast("Write a title or a message first.".into(), cx);
            }
            push_payload(&title, &message)
        };
        self.run(DeviceAction::SendPush { bundle_id, payload }, cx);
    }

    fn toast(&self, text: String, cx: &mut Context<Self>) {
        common::update_store(cx, true, |s, _| {
            s.push_toast(crate::bridge::Toast::new(text), None);
        });
    }

    /// Show or hide the raw data; opening it starts from what the two fields say.
    fn set_advanced(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if on {
            let title = self.push_title.read(cx).value().to_string();
            let message = self.push_message.read(cx).value().to_string();
            let pretty =
                serde_json::to_string_pretty(&push_payload(&title, &message)).unwrap_or_default();
            self.push
                .update(cx, |t, cx| t.set_value(pretty, window, cx));
        }
        self.push_advanced = on;
        cx.notify();
    }

    /// Read apps and media again when the device in view or its state changes.
    fn sync_loaded(&mut self, device: Option<&DeviceSummary>, cx: &mut Context<Self>) {
        let key = device.map(|d| (d.id.clone(), d.state));
        if key == self.loaded_for {
            return;
        }
        self.loaded_for = key.clone();
        self.confirm_clear = None;
        if let Some((id, _)) = key {
            cx.defer(move |cx| device_control::refresh_device(id, cx));
        }
    }

    fn action(
        &self,
        id: &'static str,
        label: &'static str,
        glyph: IconName,
        enabled: bool,
        action: DeviceAction,
        cx: &mut Context<Self>,
    ) -> SignalButton {
        let entity = cx.entity().downgrade();
        SignalButton::new(id)
            .label(label)
            .icon(glyph)
            .enabled(enabled)
            .on_click(move |_, _, cx| {
                let action = action.clone();
                let _ = entity.update(cx, |this, cx| this.run(action, cx));
            })
    }

    fn render_device_card(
        &mut self,
        device: &ControlledDevice,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let d = &device.summary;
        let busy = device.running.is_some();
        let booted = d.state.is_booted();
        let can = |capability: Capability| !busy && booted && d.supports(capability);
        let power = if booted {
            self.action(
                "overview-shutdown",
                "Turn off",
                IconName::Power,
                !busy && d.supports(Capability::Power),
                DeviceAction::Shutdown,
                cx,
            )
        } else {
            self.action(
                "overview-boot",
                "Start device",
                IconName::Play,
                !busy && d.supports(Capability::Power),
                DeviceAction::Boot,
                cx,
            )
            .primary()
            .accent(*accent)
        };
        let detail = match (device.running, booted) {
            (Some(label), _) => label.to_string(),
            (None, true) => "Screenshots, recordings and light or dark mode.".to_string(),
            (None, false) => format!("Start {} to use these controls.", d.name),
        };
        let header = signal::card_header(
            device_kind_icon(d.kind.into()),
            "Device",
            Some(detail.into()),
            Some(power.into_any_element()),
            accent,
            palette,
        );
        let body = card(palette).child(header);
        if !booted {
            return body.into_any_element();
        }
        let recording = if d.recording {
            self.action(
                "overview-record-stop",
                "Stop recording",
                IconName::CircleStop,
                !busy,
                DeviceAction::StopRecording,
                cx,
            )
            .danger()
        } else {
            self.action(
                "overview-record-start",
                "Record screen",
                IconName::Video,
                can(Capability::Recording),
                DeviceAction::StartRecording,
                cx,
            )
        };
        let capture = signal::wrap_row()
            .child(self.action(
                "overview-screenshot",
                "Take screenshot",
                IconName::Camera,
                can(Capability::Screenshot),
                DeviceAction::Screenshot,
                cx,
            ))
            .child(recording);
        let appearance = signal::wrap_row()
            .child(self.action(
                "overview-light",
                "Light",
                IconName::Sun,
                can(Capability::Appearance),
                DeviceAction::SetAppearance {
                    appearance: Appearance::Light,
                },
                cx,
            ))
            .child(self.action(
                "overview-dark",
                "Dark",
                IconName::Moon,
                can(Capability::Appearance),
                DeviceAction::SetAppearance {
                    appearance: Appearance::Dark,
                },
                cx,
            ));
        body.child(signal::group("Capture", accent, palette, capture))
            .child(signal::group("Appearance", accent, palette, appearance))
            .into_any_element()
    }

    fn render_link_card(
        &mut self,
        enabled: bool,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity().downgrade();
        let entry = div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(signal::text_field(&self.link)),
            )
            .child(
                SignalButton::new("overview-open-link")
                    .label("Open")
                    .icon(IconName::ExternalLink)
                    .primary()
                    .accent(*accent)
                    .enabled(enabled)
                    .on_click(move |_, _, cx| {
                        let _ = entity.update(cx, |this, cx| this.open_link(cx));
                    }),
            );
        card(palette)
            .child(signal::card_header(
                IconName::Link,
                "Open a link",
                Some("Open a web page, or a link into an app, on the device.".into()),
                None,
                accent,
                palette,
            ))
            .child(entry)
            .into_any_element()
    }

    fn render_app_card(
        &mut self,
        device: &ControlledDevice,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let d = &device.summary;
        let busy = device.running.is_some();
        let can = |capability: Capability| !busy && d.state.is_booted() && d.supports(capability);
        let plain = |detail: &str| {
            card(palette)
                .child(signal::card_header(
                    IconName::AppWindow,
                    "App",
                    Some(SharedString::from(detail.to_string())),
                    None,
                    accent,
                    palette,
                ))
                .into_any_element()
        };
        if !d.state.is_booted() {
            return plain("Start the device to control its apps.");
        }
        if device.apps.is_empty() {
            return plain("Reading the apps on this device");
        }
        let target = self.target_bundle(device, cx);
        let Some(bundle) = target.clone() else {
            let picker = self.app_picker(device, None, cx);
            return card(palette)
                .child(signal::card_header(
                    IconName::AppWindow,
                    "App",
                    Some("Pick the app to work with.".into()),
                    Some(picker),
                    accent,
                    palette,
                ))
                .into_any_element();
        };
        let name = device
            .apps
            .iter()
            .find(|a| a.bundle_id == bundle)
            .map_or_else(|| bundle.clone(), |a| a.name.clone());
        let picker = self.app_picker(device, target, cx);
        let lifecycle = can(Capability::AppLifecycle);
        let controls = signal::wrap_row()
            .child(self.action(
                "overview-launch",
                "Open app",
                IconName::Play,
                lifecycle,
                DeviceAction::LaunchApp {
                    bundle_id: bundle.clone(),
                },
                cx,
            ))
            .child(self.action(
                "overview-terminate",
                "Close app",
                IconName::Square,
                lifecycle,
                DeviceAction::TerminateApp {
                    bundle_id: bundle.clone(),
                },
                cx,
            ));
        let mut card = card(palette)
            .child(signal::identity_header(
                IconName::AppWindow,
                name,
                bundle.clone(),
                Some(picker),
                accent,
                palette,
            ))
            .child(signal::group("Control", accent, palette, controls));
        if d.supports(Capability::ClearData) {
            let content = self.render_clear(&bundle, can(Capability::ClearData), palette, cx);
            card = card.child(signal::group("Reset", accent, palette, content));
        }
        card.into_any_element()
    }

    fn render_permissions_card(
        &mut self,
        device: &ControlledDevice,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let bundle = self.target_bundle(device, cx).unwrap_or_default();
        let enabled = device.running.is_none() && device.summary.supports(Capability::Permissions);
        let content = self.render_permissions(device, &bundle, enabled, cx);
        card(palette)
            .child(signal::card_header(
                IconName::ShieldCheck,
                "Permissions",
                Some("Allow or deny what this app may use.".into()),
                None,
                accent,
                palette,
            ))
            .child(content)
            .into_any_element()
    }

    fn render_notification_card(
        &mut self,
        device: &ControlledDevice,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let bundle = self.target_bundle(device, cx).unwrap_or_default();
        let enabled = device.running.is_none() && device.summary.supports(Capability::Push);
        let content = self.render_notification(&bundle, enabled, accent, palette, cx);
        card(palette)
            .child(signal::card_header(
                IconName::Bell,
                "Test notification",
                Some("Send a notification to this app on the device.".into()),
                None,
                accent,
                palette,
            ))
            .child(content)
            .into_any_element()
    }

    fn render_overview_card(
        &mut self,
        which: OverviewCard,
        device: &ControlledDevice,
        apps: &[ApplicationEntry],
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match which {
            OverviewCard::Device => self.render_device_card(device, accent, palette, cx),
            OverviewCard::App => self.render_app_card(device, accent, palette, cx),
            OverviewCard::Permissions => self.render_permissions_card(device, accent, palette, cx),
            OverviewCard::Link => {
                let enabled = device.running.is_none() && device.summary.state.is_booted();
                self.render_link_card(enabled, accent, palette, cx)
            }
            OverviewCard::Notification => {
                self.render_notification_card(device, accent, palette, cx)
            }
            OverviewCard::Media => render_media(&device.media, accent, palette),
            OverviewCard::Apps => render_apps_card(apps, accent, palette),
        }
    }

    fn render_notification(
        &mut self,
        bundle: &str,
        enabled: bool,
        accent: &PlatformAccent,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let advanced = self.push_advanced;
        let send_bundle = bundle.to_string();
        let send = cx.entity().downgrade();
        let toggle = cx.entity().downgrade();
        let fields = div()
            .w_full()
            .flex()
            .flex_wrap()
            .gap(px(space::XL))
            .child(
                labelled("Title", signal::text_field(&self.push_title), palette)
                    .flex_1()
                    .min_w(px(layout::FIELD_MIN_WIDTH)),
            )
            .child(
                labelled("Message", signal::text_field(&self.push_message), palette)
                    .flex_1()
                    .min_w(px(layout::FIELD_MIN_WIDTH)),
            )
            .when(advanced, |el| {
                el.child(labelled(
                    "Notification data (for developers)",
                    Textarea::new(&self.push).h(px(120.)),
                    palette,
                ))
            });
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .child(fields)
            .child(
                signal::wrap_row()
                    .child(
                        SignalButton::new("overview-send-push")
                            .label("Send notification")
                            .icon(IconName::Bell)
                            .primary()
                            .accent(*accent)
                            .enabled(enabled)
                            .on_click(move |_, _, cx| {
                                let bundle = send_bundle.clone();
                                let _ = send.update(cx, |this, cx| this.send_push(bundle, cx));
                            }),
                    )
                    .child(
                        SignalButton::new("overview-push-advanced")
                            .label("Advanced")
                            .icon(if advanced {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .tool()
                            .selected(advanced)
                            .accent(*accent)
                            .on_click(move |_, window, cx| {
                                let _ = toggle.update(cx, |this, cx| {
                                    this.set_advanced(!this.push_advanced, window, cx)
                                });
                            }),
                    ),
            )
            .into_any_element()
    }

    fn app_picker(
        &self,
        device: &ControlledDevice,
        target: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = if target.is_some() {
            "Change app"
        } else {
            "Choose app"
        };
        let entity = cx.entity().downgrade();
        let menu_apps: Vec<(String, String, bool)> = device
            .apps
            .iter()
            .map(|a| (a.bundle_id.clone(), a.name.clone(), a.user_installed))
            .collect();
        signal::picker("overview-target-app", label, None, cx)
            .dropdown_menu(move |mut menu, _, _| {
                let mut added_system = !menu_apps.iter().any(|(_, _, user)| *user);
                for (bundle, name, user) in &menu_apps {
                    if !*user && !added_system {
                        menu = menu.separator();
                        added_system = true;
                    }
                    let entity = entity.clone();
                    let bundle = bundle.clone();
                    let checked = target.as_deref() == Some(bundle.as_str());
                    menu = menu.item(PopupMenuItem::new(name.clone()).checked(checked).on_click(
                        move |_, _, cx| {
                            let bundle = bundle.clone();
                            let _ = entity.update(cx, |this, cx| {
                                this.target_app = Some(bundle);
                                this.confirm_clear = None;
                                cx.notify();
                            });
                        },
                    ));
                }
                menu
            })
            .into_any_element()
    }

    fn render_permissions(
        &mut self,
        device: &ControlledDevice,
        bundle: &str,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let services = PermissionService::for_kind(device.summary.kind);
        if !services.contains(&self.permission)
            && let Some(first) = services.first()
        {
            self.permission = *first;
        }
        let permission = self.permission;
        let entity = cx.entity().downgrade();
        let service_picker =
            signal::picker("overview-permission-service", permission.label(), None, cx)
                .dropdown_menu(move |mut menu, _, _| {
                    for &service in &services {
                        let entity = entity.clone();
                        menu = menu.item(
                            PopupMenuItem::new(service.label())
                                .checked(service == permission)
                                .on_click(move |_, _, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        this.permission = service;
                                        cx.notify();
                                    });
                                }),
                        );
                    }
                    menu
                });
        let mut row = signal::wrap_row().child(service_picker);
        for (id, label, glyph, change) in [
            (
                "overview-permission-grant",
                "Allow",
                IconName::CircleCheck,
                PermissionChange::Grant,
            ),
            (
                "overview-permission-revoke",
                "Deny",
                IconName::CircleX,
                PermissionChange::Revoke,
            ),
            (
                "overview-permission-reset",
                "Ask again",
                IconName::RefreshCw,
                PermissionChange::Reset,
            ),
        ] {
            row = row.child(self.action(
                id,
                label,
                glyph,
                enabled,
                DeviceAction::SetPermission {
                    bundle_id: bundle.to_string(),
                    service: permission,
                    change,
                },
                cx,
            ));
        }
        row.into_any_element()
    }

    fn render_clear(
        &mut self,
        bundle: &str,
        enabled: bool,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let entity = cx.entity().downgrade();
        if self.confirm_clear.as_deref() == Some(bundle) {
            return div()
                .flex()
                .flex_col()
                .gap(px(space::MD))
                .child(muted_line(
                    "This deletes the app's saved files and settings on the device. It can't be undone.",
                    palette,
                ))
                .child(
                    signal::wrap_row()
                        .child(
                            SignalButton::new("overview-clear-cancel")
                                .label("Keep data")
                                .on_click(move |_, _, cx| {
                                    let _ = entity.update(cx, |this, cx| {
                                        this.confirm_clear = None;
                                        cx.notify();
                                    });
                                }),
                        )
                        .child(
                            self.action(
                                "overview-clear-confirm",
                                "Reset app data",
                                IconName::Trash,
                                enabled,
                                DeviceAction::ClearAppData {
                                    bundle_id: bundle.to_string(),
                                },
                                cx,
                            )
                            .danger(),
                        ),
                )
                .into_any_element();
        }
        let pending = bundle.to_string();
        signal::wrap_row()
            .child(
                SignalButton::new("overview-clear")
                    .label("Reset app data")
                    .icon(IconName::Trash)
                    .danger()
                    .enabled(enabled)
                    .on_click(move |_, _, cx| {
                        let pending = pending.clone();
                        let _ = entity.update(cx, |this, cx| {
                            this.confirm_clear = Some(pending);
                            cx.notify();
                        });
                    }),
            )
            .into_any_element()
    }
}

fn render_apps_card(
    apps: &[ApplicationEntry],
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> AnyElement {
    let rows = apps.iter().take(OVERVIEW_APPS_MAX).map(|app| {
        let id = app.id.clone();
        div()
            .id(SharedString::from(format!("shell-overview-app-{}", app.id)))
            .w_full()
            .min_h(px(layout::CONTROL_HEIGHT))
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::MD))
            .rounded(px(radii::CONTROL))
            .cursor_pointer()
            .hover(|s| s.bg(palette.hover.to_hsla()))
            .tooltip_text(format!("Show {} in Network", app.name))
            .on_click(move |_, _, cx| {
                let id = id.clone();
                common::update_store(cx, true, |s, _| {
                    s.select_shell_app(Some(id));
                    s.select_shell_section(ShellSection::Network);
                });
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(typography::LABEL))
                    .child(app.name.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(typography::CAPTION))
                    .text_color(palette.text_secondary.to_hsla())
                    .child(SharedString::from(format!("{} requests", app.count))),
            )
            .child(icon(IconName::ChevronRight, layout::ICON_SM, palette.muted))
    });
    card(palette)
        .child(signal::card_header(
            IconName::Network,
            "Apps using the network",
            Some("Click an app to see its requests.".into()),
            None,
            accent,
            palette,
        ))
        .map(|el| {
            if apps.is_empty() {
                el.child(muted_line(
                    "No requests from this device yet. Turn on recording and use an app.",
                    palette,
                ))
            } else {
                el.gap(px(space::XS)).children(rows)
            }
        })
        .into_any_element()
}

fn card(palette: &StreamglassPalette) -> gpui_kit::Div {
    signal::grid_card(palette)
}

fn labelled(
    label: &'static str,
    field: impl IntoElement,
    palette: &StreamglassPalette,
) -> gpui_kit::Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(space::MD))
        .child(
            div()
                .text_size(px(typography::LABEL))
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(palette.text_secondary.to_hsla())
                .child(label),
        )
        .child(field)
}

/// Plain words for QA: what the device is doing, without simulator jargon.
fn state_word(state: DeviceState) -> &'static str {
    match state {
        DeviceState::Booted => "Running",
        DeviceState::Booting => "Starting",
        DeviceState::ShuttingDown => "Turning off",
        DeviceState::Shutdown => "Stopped",
        DeviceState::Unknown => "Not available",
    }
}

fn plain_kind(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::AllDevices => "All devices",
        DeviceKind::Mac => "This Mac",
        DeviceKind::IosSimulator => "Simulator",
        DeviceKind::AndroidEmulator => "Emulator",
        DeviceKind::AndroidDevice => "Phone or tablet",
        DeviceKind::NetworkClient => "Another device on your network",
    }
}

fn muted_line(text: impl Into<SharedString>, palette: &StreamglassPalette) -> gpui_kit::Div {
    div()
        .text_size(px(typography::LABEL))
        .text_color(palette.text_secondary.to_hsla())
        .child(text.into())
}

fn status_tone(state: DeviceState, palette: &StreamglassPalette) -> Color {
    match state {
        DeviceState::Booted => palette.q_ok,
        DeviceState::Booting | DeviceState::ShuttingDown => palette.q_warn,
        DeviceState::Shutdown | DeviceState::Unknown => palette.muted,
    }
}

fn render_media(
    media: &[DeviceMedia],
    accent: &PlatformAccent,
    palette: &StreamglassPalette,
) -> AnyElement {
    let card = card(palette).child(signal::card_header(
        IconName::Image,
        "Screenshots and recordings",
        Some("Saved on this Mac. Click one to open it.".into()),
        None,
        accent,
        palette,
    ));
    if media.is_empty() {
        return card
            .child(muted_line(
                "Nothing yet. Screenshots and recordings you take here show up in this list.",
                palette,
            ))
            .into_any_element();
    }
    let rows = media.iter().enumerate().map(|(ix, item)| {
        let open_path: PathBuf = item.path.clone();
        let reveal_path = item.path.clone();
        let (kind, glyph) = match item.kind {
            MediaKind::Screenshot => ("Screenshot", IconName::Camera),
            MediaKind::Recording => ("Recording", IconName::Video),
        };
        div()
            .id(SharedString::from(format!("overview-media-{ix}")))
            .w_full()
            .min_h(px(layout::CONTROL_HEIGHT))
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::MD))
            .rounded(px(radii::CONTROL))
            .cursor_pointer()
            .hover(|s| s.bg(palette.hover.to_hsla()))
            .tooltip_text(format!("Open {kind}"))
            .on_click(move |_, _, cx| cx.open_with_system(&open_path))
            .child(icon(glyph, 14., palette.text_secondary))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(typography::LABEL))
                    .child(item.file_name.clone()),
            )
            .child(
                SignalButton::new(SharedString::from(format!("overview-media-reveal-{ix}")))
                    .icon(IconName::FolderOpen)
                    .tool()
                    .tooltip("Show in Finder")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.reveal_path(&reveal_path);
                    }),
            )
            .into_any_element()
    });
    card.gap(px(space::SM)).children(rows).into_any_element()
}

impl SectionPanel for OverviewPanel {
    fn header_tools(
        &mut self,
        _: &StreamglassPalette,
        accent: &PlatformAccent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(device) = self.controlled_device(cx) else {
            return Vec::new();
        };
        let d = &device.summary;
        let ready = device.running.is_none() && d.state.is_booted();
        let mut tools = vec![
            self.action(
                "overview-tool-screenshot",
                "Screenshot",
                IconName::Camera,
                ready && d.supports(Capability::Screenshot),
                DeviceAction::Screenshot,
                cx,
            )
            .tool()
            .tooltip("Take a screenshot of the device")
            .into_any_element(),
        ];
        let record = if d.recording {
            self.action(
                "overview-tool-record",
                "Stop",
                IconName::CircleStop,
                device.running.is_none(),
                DeviceAction::StopRecording,
                cx,
            )
            .tool()
            .selected(true)
            .accent(*accent)
            .tooltip("Stop recording the screen")
        } else {
            self.action(
                "overview-tool-record",
                "Record",
                IconName::Video,
                ready && d.supports(Capability::Recording),
                DeviceAction::StartRecording,
                cx,
            )
            .tool()
            .tooltip("Record the device screen")
        };
        tools.push(record.into_any_element());
        let id = d.id.clone();
        tools.push(
            SignalButton::new("overview-tool-refresh")
                .icon(IconName::RefreshCw)
                .tool()
                .tooltip("Refresh device details")
                .on_click(move |_, _, cx| {
                    device_control::refresh_catalog(cx);
                    device_control::refresh_device(id.clone(), cx);
                })
                .into_any_element(),
        );
        tools
    }
}

impl Render for OverviewPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = signal::current_accent(cx);
        let controlled = self.controlled_device(cx);
        self.sync_loaded(controlled.as_ref().map(|d| &d.summary), cx);

        let (device, kind, title, apps, requests, source_error) = {
            let s = self.store.read(cx);
            let device = s.filters.device.clone();
            let kind = s.shell_device_kind();
            let title = device
                .as_deref()
                .map_or_else(|| kind.label().to_string(), |id| s.shell_device_name(id));
            let source_error = s.device_catalog.as_ref().and_then(|c| {
                c.sources
                    .iter()
                    .find(|src| src.kind.id_prefix() == kind_prefix(kind))
                    .and_then(|src| src.error.clone())
            });
            (
                device.clone(),
                kind,
                title,
                s.shell_applications(device.as_deref()),
                s.stable_filtered_count(),
                source_error,
            )
        };

        let subtitle = controlled.as_ref().map_or_else(
            || plain_kind(kind).to_string(),
            |d| {
                [
                    Some(plain_kind(kind).to_string()),
                    d.summary.os_version.clone(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ")
            },
        );
        let mut header_actions: Vec<AnyElement> = Vec::new();
        if let Some(d) = controlled.as_ref() {
            let word = d.running.map_or_else(
                || state_word(d.summary.state).to_string(),
                |l| l.to_string(),
            );
            header_actions.push(
                signal::status_chip(word, status_tone(d.summary.state, &palette), &palette)
                    .into_any_element(),
            );
        }
        header_actions.push(
            SignalButton::new("shell-connect-device")
                .label("Connect a device")
                .icon(IconName::Smartphone)
                .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenConnectDevice), cx))
                .into_any_element(),
        );

        let wanted = tools_plan::basics_for(tools_plan::family_of(kind.platform()));
        self.tools.update(cx, |t, cx| {
            t.set_wanted(wanted, cx);
            t.ensure_checked(cx);
        });
        let tools_needed = self.tools.read(cx).visible();

        let stats = signal::card_grid()
            .child(signal::stat_tile(
                "Requests",
                requests.to_string(),
                Some("Shown in Network".into()),
                palette.text,
                &palette,
            ))
            .child(signal::stat_tile(
                "Apps",
                apps.len().to_string(),
                Some("Using the network".into()),
                palette.text,
                &palette,
            ))
            .when_some(controlled.as_ref(), |el, d| {
                el.child(signal::stat_tile(
                    "Saved captures",
                    d.media.len().to_string(),
                    Some("Screenshots and recordings".into()),
                    palette.text,
                    &palette,
                ))
            });

        let device_rows: Vec<gpui_kit::Div> = match &controlled {
            Some(d) => {
                let facts = OverviewFacts::new(
                    d.summary.state.is_booted(),
                    !d.apps.is_empty() && self.target_bundle(d, cx).is_some(),
                    |capability| d.summary.supports(capability),
                );
                let mut rows = Vec::new();
                for row in plan::overview_rows(facts) {
                    let mut grid = signal::card_grid();
                    for which in row {
                        grid = grid.child(
                            self.render_overview_card(which, d, &apps, &accent, &palette, cx),
                        );
                    }
                    rows.push(grid);
                }
                rows
            }
            None => vec![
                signal::card_grid().child(signal::notice(
                    device_kind_icon(kind),
                    "Device controls",
                    quick_actions_hint(kind, device.is_some(), source_error),
                    None,
                    &accent,
                    &palette,
                )),
                signal::card_grid().child(render_apps_card(&apps, &accent, &palette)),
            ],
        };

        div()
            .id("overview-page")
            .size_full()
            .overflow_y_scroll()
            .bg(palette.bg.to_hsla())
            .child(
                signal::page()
                    .child(signal::page_header(
                        title,
                        Some(subtitle.into()),
                        header_actions,
                        &palette,
                    ))
                    .when(tools_needed, |el| el.child(self.tools.clone()))
                    .child(stats)
                    .children(device_rows),
            )
    }
}

fn kind_prefix(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::IosSimulator => "ios-simulator",
        DeviceKind::AndroidEmulator => "android-emulator",
        DeviceKind::AndroidDevice => "android-device",
        _ => "",
    }
}

/// Why no quick actions show for the device in view.
fn quick_actions_hint(kind: DeviceKind, picked: bool, source_error: Option<String>) -> String {
    match kind {
        DeviceKind::IosSimulator | DeviceKind::AndroidEmulator | DeviceKind::AndroidDevice => {
            source_error.unwrap_or_else(|| {
                "Looking for this device. If it was removed, pick another one at the top left."
                    .to_string()
            })
        }
        _ if !picked => {
            "Choose an iPhone simulator or an Android device at the top left to use these controls."
                .to_string()
        }
        _ => "These controls work with iPhone simulators and Android devices.".to_string(),
    }
}
