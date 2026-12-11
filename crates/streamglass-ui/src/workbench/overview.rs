//! Device-first shell: the Overview section. Shows the device and app in view, the apps seen in
//! traffic, and quick actions for devices a driver controls (iOS simulators and Android).

use std::path::PathBuf;

use crate::zoom::px;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div,
};
use serde_json::Value;
use streamglass_platform::device_control::{
    Appearance, Capability, DeviceAction, DeviceApp, DeviceMedia, DeviceState, DeviceSummary,
    MediaKind, PermissionChange, PermissionService,
};

use super::common::{self, TooltipText as _, icon};
use super::device_control;
use super::sections::device_kind_icon;
use crate::actions::OpenConnectDevice;
use crate::components::{self, badge, card, h3, muted, primary_button};
use crate::shell::{DeviceKind, ShellSection};
use crate::state::{AppStore, StoreEvent};
use crate::theme::{ActiveStreamglassTheme, StreamglassPalette, radii, space, typography};

/// Apps listed on the Overview before the rest is left to the Network section.
const OVERVIEW_APPS_MAX: usize = 8;

const DEFAULT_PUSH: &str =
    r#"{"aps":{"alert":{"title":"Streamglass","body":"Test notification"},"sound":"default"}}"#;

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
    push: Entity<TextareaState>,
    /// Bundle id the app actions target; the app in view wins when it runs on the device.
    target_app: Option<String>,
    permission: PermissionService,
    /// Bundle id waiting for a second click on Clear app data.
    confirm_clear: Option<String>,
    /// Device and state whose apps and media were last read.
    loaded_for: Option<(String, DeviceState)>,
    _subscriptions: Vec<Subscription>,
}

impl OverviewPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let link =
            cx.new(|cx| InputState::new(window, cx).placeholder("myapp://path or https://…"));
        let push = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(3)
                .default_value(DEFAULT_PUSH)
        });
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
            push,
            target_app: None,
            permission: PermissionService::Photos,
            confirm_clear: None,
            loaded_for: None,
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
        let raw = self.push.read(cx).value().to_string();
        match serde_json::from_str::<Value>(&raw) {
            Ok(payload) => self.run(DeviceAction::SendPush { bundle_id, payload }, cx),
            Err(error) => common::update_store(cx, true, |s, _| {
                s.push_toast(
                    crate::bridge::Toast::new(format!(
                        "The push payload is not valid JSON: {error}"
                    )),
                    None,
                );
            }),
        }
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

    fn action_button(
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        enabled: bool,
        action: DeviceAction,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .label(label.into())
            .small()
            .disabled(!enabled)
            .when(enabled, |b| {
                b.cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.run(action.clone(), cx)))
            })
    }

    fn render_quick_actions(
        &mut self,
        device: &ControlledDevice,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let d = &device.summary;
        let busy = device.running.is_some();
        let booted = d.state.is_booted();
        let can = |capability: Capability| !busy && booted && d.supports(capability);

        let state_tone = if booted {
            palette.signal_online
        } else {
            palette.muted
        };
        let power = if booted {
            self.action_button(
                "overview-shutdown",
                "Shut down",
                !busy && d.supports(Capability::Power),
                DeviceAction::Shutdown,
                cx,
            )
        } else {
            self.action_button(
                "overview-boot",
                "Boot",
                !busy && d.supports(Capability::Power),
                DeviceAction::Boot,
                cx,
            )
            .primary()
        };
        let status = div()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .child(badge(d.state.label(), state_tone, palette))
            .when_some(d.os_version.clone(), |el, os| el.child(muted(os, palette)))
            .when_some(device.running, |el, label| {
                el.child(muted(format!("{label}…"), palette))
            })
            .child(div().flex_1())
            .child(power);

        if !booted {
            return card(palette)
                .child(status)
                .child(muted(
                    format!("Boot {} to take screenshots, open links and more.", d.name),
                    palette,
                ))
                .into_any_element();
        }

        let recording = if d.recording {
            self.action_button(
                "overview-record-stop",
                "Stop recording",
                !busy,
                DeviceAction::StopRecording,
                cx,
            )
        } else {
            self.action_button(
                "overview-record-start",
                "Record screen",
                can(Capability::Recording),
                DeviceAction::StartRecording,
                cx,
            )
        };
        let capture_row = row()
            .child(self.action_button(
                "overview-screenshot",
                "Screenshot",
                can(Capability::Screenshot),
                DeviceAction::Screenshot,
                cx,
            ))
            .child(recording)
            .child(div().flex_1())
            .child(self.action_button(
                "overview-light",
                "Light",
                can(Capability::Appearance),
                DeviceAction::SetAppearance {
                    appearance: Appearance::Light,
                },
                cx,
            ))
            .child(self.action_button(
                "overview-dark",
                "Dark",
                can(Capability::Appearance),
                DeviceAction::SetAppearance {
                    appearance: Appearance::Dark,
                },
                cx,
            ));

        let link_enabled = can(Capability::OpenUrl);
        let link_row = labeled(
            "Open a link",
            row()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Input::new(&self.link).small()),
                )
                .child(
                    Button::new("overview-open-link")
                        .label("Open")
                        .small()
                        .disabled(!link_enabled)
                        .when(link_enabled, |b| {
                            b.cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.open_link(cx)))
                        }),
                ),
            palette,
        );

        let target = self.target_bundle(device, cx);
        let app_section = self.render_app_actions(device, target, &can, palette, cx);

        card(palette)
            .gap(px(space::LG))
            .child(status)
            .child(capture_row)
            .child(link_row)
            .child(app_section)
            .into_any_element()
    }

    fn render_app_actions(
        &mut self,
        device: &ControlledDevice,
        target: Option<String>,
        can: &dyn Fn(Capability) -> bool,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if device.apps.is_empty() {
            return muted("Reading installed apps…", palette).into_any_element();
        }
        let target_name = target.as_deref().map_or_else(
            || "Pick an app".to_string(),
            |bundle| {
                device
                    .apps
                    .iter()
                    .find(|a| a.bundle_id == bundle)
                    .map_or_else(|| bundle.to_string(), |a| a.name.clone())
            },
        );
        let entity = cx.entity().downgrade();
        let menu_apps: Vec<(String, String, bool)> = device
            .apps
            .iter()
            .map(|a| (a.bundle_id.clone(), a.name.clone(), a.user_installed))
            .collect();
        let current = target.clone();
        let picker = Button::new("overview-target-app")
            .label(target_name)
            .small()
            .cursor_pointer()
            .dropdown_menu(move |mut menu, _, _| {
                let mut added_system = !menu_apps.iter().any(|(_, _, user)| *user);
                for (bundle, name, user) in menu_apps.iter() {
                    if !*user && !added_system {
                        menu = menu.separator();
                        added_system = true;
                    }
                    let entity = entity.clone();
                    let bundle = bundle.clone();
                    let checked = current.as_deref() == Some(bundle.as_str());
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
            });

        let Some(bundle) = target else {
            return labeled("App", row().child(picker), palette).into_any_element();
        };

        let lifecycle = can(Capability::AppLifecycle);
        let app_row = row()
            .child(picker)
            .child(div().flex_1())
            .child(self.action_button(
                "overview-launch",
                "Launch",
                lifecycle,
                DeviceAction::LaunchApp {
                    bundle_id: bundle.clone(),
                },
                cx,
            ))
            .child(self.action_button(
                "overview-terminate",
                "Quit",
                lifecycle,
                DeviceAction::TerminateApp {
                    bundle_id: bundle.clone(),
                },
                cx,
            ));

        let push_enabled = can(Capability::Push);
        let push_bundle = bundle.clone();
        let push_row = labeled(
            "Push notification",
            div()
                .flex()
                .flex_col()
                .gap(px(space::SM))
                .child(Textarea::new(&self.push).h(px(64.)))
                .child(
                    row().child(div().flex_1()).child(
                        Button::new("overview-send-push")
                            .label("Send push")
                            .small()
                            .disabled(!push_enabled)
                            .when(push_enabled, |b| {
                                b.cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send_push(push_bundle.clone(), cx)
                                    }))
                            }),
                    ),
                ),
            palette,
        );

        let services = PermissionService::for_kind(device.summary.kind);
        if !services.contains(&self.permission)
            && let Some(first) = services.first()
        {
            self.permission = *first;
        }
        let permission = self.permission;
        let entity = cx.entity().downgrade();
        let service_picker = Button::new("overview-permission-service")
            .label(permission.label())
            .small()
            .cursor_pointer()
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
        let permissions_enabled = can(Capability::Permissions);
        let mut permission_row = row().child(service_picker).child(div().flex_1());
        for (id, change) in [
            ("overview-permission-grant", PermissionChange::Grant),
            ("overview-permission-revoke", PermissionChange::Revoke),
            ("overview-permission-reset", PermissionChange::Reset),
        ] {
            permission_row = permission_row.child(self.action_button(
                id,
                change.label(),
                permissions_enabled,
                DeviceAction::SetPermission {
                    bundle_id: bundle.clone(),
                    service: permission,
                    change,
                },
                cx,
            ));
        }

        let clear_enabled = can(Capability::ClearData);
        let confirming = self.confirm_clear.as_deref() == Some(bundle.as_str());
        let clear_row = if confirming {
            row()
                .child(div().flex_1().child(muted(
                    "Delete this app's documents, caches and settings on the device?",
                    palette,
                )))
                .child(
                    Button::new("overview-clear-cancel")
                        .label("Cancel")
                        .small()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirm_clear = None;
                            cx.notify();
                        })),
                )
                .child(
                    self.action_button(
                        "overview-clear-confirm",
                        "Clear app data",
                        clear_enabled,
                        DeviceAction::ClearAppData {
                            bundle_id: bundle.clone(),
                        },
                        cx,
                    )
                    .danger(),
                )
        } else {
            let pending = bundle.clone();
            row().child(div().flex_1()).child(
                Button::new("overview-clear")
                    .label("Clear app data…")
                    .small()
                    .disabled(!clear_enabled)
                    .when(clear_enabled, |b| {
                        b.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_clear = Some(pending.clone());
                                cx.notify();
                            }))
                    }),
            )
        };

        div()
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .child(labeled("App", app_row, palette))
            .child(push_row)
            .child(labeled("Permissions", permission_row, palette))
            .child(clear_row)
            .into_any_element()
    }
}

fn row() -> gpui_kit::Div {
    div().flex().items_center().gap(px(space::SM))
}

fn labeled(
    label: &'static str,
    body: impl IntoElement,
    palette: &StreamglassPalette,
) -> gpui_kit::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(space::XS))
        .child(
            div()
                .text_size(px(typography::FOOTER_CHIP))
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.muted.to_hsla())
                .child(SharedString::from(label)),
        )
        .child(body)
}

fn render_media(media: &[DeviceMedia], palette: &StreamglassPalette) -> AnyElement {
    if media.is_empty() {
        return muted(
            "Screenshots and recordings you take here are listed here.",
            palette,
        )
        .into_any_element();
    }
    let rows = media.iter().enumerate().map(|(ix, item)| {
        let open_path: PathBuf = item.path.clone();
        let reveal_path = item.path.clone();
        let kind = match item.kind {
            MediaKind::Screenshot => "Screenshot",
            MediaKind::Recording => "Recording",
        };
        div()
            .id(SharedString::from(format!("overview-media-{ix}")))
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::MD))
            .py(px(space::SM))
            .rounded(px(radii::SELECTED_ROW))
            .cursor_pointer()
            .hover(|s| s.bg(palette.hover.to_hsla()))
            .tooltip_text("Open")
            .on_click(move |_, _, cx| cx.open_with_system(&open_path))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(item.file_name.clone()),
            )
            .child(muted(kind, palette))
            .child(
                div()
                    .id(SharedString::from(format!("overview-media-reveal-{ix}")))
                    .cursor_pointer()
                    .tooltip_text("Show in Finder")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.reveal_path(&reveal_path);
                    })
                    .child(icon(
                        gpui_kit::assets::IconName::FolderOpen,
                        14.,
                        palette.text_secondary,
                    )),
            )
            .into_any_element()
    });
    card(palette)
        .gap(px(space::XXS))
        .p(px(space::XS))
        .children(rows)
        .into_any_element()
}

impl Render for OverviewPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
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

        let stat = |label: &'static str, value: String| {
            card(&palette)
                .flex_1()
                .min_w_0()
                .child(muted(label, &palette))
                .child(
                    div()
                        .text_size(px(typography::H1))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(SharedString::from(value)),
                )
        };

        let subtitle = controlled
            .as_ref()
            .and_then(|d| d.summary.model.clone())
            .map_or_else(
                || kind.label().to_string(),
                |model| format!("{} · {model}", kind.label()),
            );
        let header = div()
            .flex()
            .items_center()
            .gap(px(space::LG))
            .child(icon(device_kind_icon(kind), 28., palette.text_secondary))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(components::h2(title).truncate())
                    .child(muted(subtitle, &palette)),
            )
            .child(primary_button(
                "shell-connect-device",
                "Connect a device…",
                false,
                |_, window, cx| window.dispatch_action(Box::new(OpenConnectDevice), cx),
            ));

        let app_rows = apps.iter().take(OVERVIEW_APPS_MAX).map(|app| {
            let id = app.id.clone();
            div()
                .id(SharedString::from(format!("shell-overview-app-{}", app.id)))
                .flex()
                .items_center()
                .gap(px(space::MD))
                .px(px(space::MD))
                .py(px(space::SM))
                .rounded(px(radii::SELECTED_ROW))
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
                .child(div().flex_1().min_w_0().truncate().child(app.name.clone()))
                .child(muted(app.count.to_string(), &palette))
                .into_any_element()
        });

        let quick_actions = match &controlled {
            Some(d) => self.render_quick_actions(d, &palette, cx),
            None => muted(
                quick_actions_hint(kind, device.is_some(), source_error),
                &palette,
            )
            .into_any_element(),
        };
        let media = controlled
            .as_ref()
            .map(|d| render_media(&d.media, &palette));

        div()
            .w_full()
            .max_w(px(760.))
            .mx_auto()
            .p(px(space::XXXL))
            .flex()
            .flex_col()
            .gap(px(space::LG))
            .child(header)
            .child(
                div()
                    .flex()
                    .gap(px(space::LG))
                    .child(stat("Requests in view", requests.to_string()))
                    .child(stat("Apps seen", apps.len().to_string())),
            )
            .child(h3("Quick actions", &palette))
            .child(quick_actions)
            .when_some(media, |el, media| {
                el.child(h3("Screenshots and recordings", &palette))
                    .child(media)
            })
            .child(h3("Apps", &palette))
            .child(if apps.is_empty() {
                muted(
                    "No app traffic from this device yet. Start capture and use an app.",
                    &palette,
                )
                .into_any_element()
            } else {
                card(&palette)
                    .gap(px(space::XXS))
                    .p(px(space::XS))
                    .children(app_rows)
                    .into_any_element()
            })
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
                "Looking for this device… If it was removed, pick another device.".to_string()
            })
        }
        _ if !picked => {
            "Pick a simulator, emulator or Android device in the device switcher to use quick actions."
                .to_string()
        }
        _ => "Quick actions work with simulators, emulators and Android devices.".to_string(),
    }
}
