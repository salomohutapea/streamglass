//! Device sections other than Network. Each section is its own view behind [`SectionPanel`],
//! which also supplies the section's header tools, so the toolbar shows only what fits the
//! section in view. [`SectionPanels`] builds each view the first time it is shown.

pub mod activity;
pub mod inspect;
pub mod logs;
pub mod profiler;
pub mod screen;
pub mod simulate;
pub mod storage;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::{
    AnyElement, AnyView, App, AppContext as _, Context, Entity, EntityId, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use streamglass_platform::device_control::{Capability, DeviceAction, DeviceSummary};

use super::device_control;
use super::overview::OverviewPanel;
use super::toolbar::Toolbar;
use crate::components::signal::{self, SignalButton};
use crate::shell::ShellSection;
use crate::theme::{PlatformAccent, StreamglassPalette};

/// A device section's view and the tools it puts in the toolbar while it is shown.
pub trait SectionPanel: Render {
    fn header_tools(
        &mut self,
        palette: &StreamglassPalette,
        accent: &PlatformAccent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement>;
}

type HeaderRender =
    Rc<dyn Fn(&StreamglassPalette, &PlatformAccent, &mut Window, &mut App) -> Vec<AnyElement>>;
type HeaderObserve = Rc<dyn Fn(&mut Context<Toolbar>) -> Subscription>;

/// Type-erased handle the toolbar uses to draw a section's tools and redraw when they change.
#[derive(Clone)]
pub struct SectionHeader {
    id: EntityId,
    render: HeaderRender,
    observe: HeaderObserve,
}

impl SectionHeader {
    #[must_use]
    pub fn of<T: SectionPanel + 'static>(entity: &Entity<T>) -> Self {
        let weak = entity.downgrade();
        let observed = entity.clone();
        Self {
            id: entity.entity_id(),
            render: Rc::new(move |palette, accent, window, cx| {
                weak.update(cx, |panel, cx| {
                    panel.header_tools(palette, accent, window, cx)
                })
                .unwrap_or_default()
            }),
            observe: Rc::new(move |cx| cx.observe(&observed, |_, _, cx| cx.notify())),
        }
    }

    #[must_use]
    pub fn id(&self) -> EntityId {
        self.id
    }

    pub fn tools(
        &self,
        palette: &StreamglassPalette,
        accent: &PlatformAccent,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        (self.render)(palette, accent, window, cx)
    }

    pub fn observe(&self, cx: &mut Context<Toolbar>) -> Subscription {
        (self.observe)(cx)
    }
}

/// Section views, built on first use and kept so each section keeps its state.
#[derive(Default)]
pub struct SectionPanels {
    views: HashMap<ShellSection, (AnyView, SectionHeader)>,
}

impl SectionPanels {
    /// The view and header for `section`; `None` for Network, which is the workbench itself.
    pub fn get(
        &mut self,
        section: ShellSection,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<(AnyView, SectionHeader)> {
        if let Some(found) = self.views.get(&section) {
            return Some(found.clone());
        }
        let built = build(section, window, cx)?;
        self.views.insert(section, built.clone());
        Some(built)
    }
}

fn erase<T: SectionPanel + 'static>(entity: Entity<T>) -> (AnyView, SectionHeader) {
    let header = SectionHeader::of(&entity);
    (entity.into(), header)
}

fn build(
    section: ShellSection,
    window: &mut Window,
    cx: &mut App,
) -> Option<(AnyView, SectionHeader)> {
    Some(match section {
        ShellSection::Network => return None,
        ShellSection::Overview => erase(cx.new(|cx| OverviewPanel::new(window, cx))),
        ShellSection::Activity => erase(cx.new(|cx| activity::ActivityPanel::new(window, cx))),
        ShellSection::Logs => erase(cx.new(|cx| logs::LogsPanel::new(window, cx))),
        ShellSection::Storage => erase(cx.new(|cx| storage::StoragePanel::new(window, cx))),
        ShellSection::Simulate => erase(cx.new(|cx| simulate::SimulatePanel::new(window, cx))),
        ShellSection::Inspect => erase(cx.new(|cx| inspect::InspectPanel::new(window, cx))),
        ShellSection::Profiler => erase(cx.new(|cx| profiler::ProfilerPanel::new(window, cx))),
        ShellSection::Screen => erase(cx.new(|cx| screen::ScreenPanel::new(window, cx))),
    })
}

/// Whether `section` is on screen now; sections only poll the device while visible.
#[must_use]
pub fn is_visible(section: ShellSection, cx: &App) -> bool {
    let s = crate::store(cx).read(cx);
    s.device_shell_enabled() && s.shell_section() == section
}

/// The device a driver controls and that is in view, if any.
#[must_use]
pub fn device_in_view(cx: &App) -> Option<DeviceSummary> {
    crate::store(cx).read(cx).shell_catalog_device().cloned()
}

/// Bundle id of the app in view on the device, when one is picked.
#[must_use]
pub fn app_in_view(cx: &App) -> Option<String> {
    crate::store(cx)
        .read(cx)
        .shell_app_bundle_id()
        .map(str::to_string)
}

/// Readable name of an installed app, falling back to its bundle id.
#[must_use]
pub fn app_name(device_id: &str, bundle: &str, cx: &App) -> String {
    crate::store(cx)
        .read(cx)
        .device_installed_apps
        .get(device_id)
        .and_then(|apps| apps.iter().find(|a| a.bundle_id == bundle))
        .map_or_else(|| bundle.to_string(), |a| a.name.clone())
}

/// Lets a read start at most once per interval, so a read that finishes and redraws the panel
/// cannot start the next one straight away.
#[derive(Default)]
pub struct Throttle {
    last: Option<Instant>,
}

impl Throttle {
    /// True when a read may start now; the next one waits for `every` (less a little slack so the
    /// ticker's own redraw lands on a due read).
    pub fn due(&mut self, every: Duration) -> bool {
        if self
            .last
            .is_some_and(|at| at.elapsed() < every.mul_f32(0.9))
        {
            return false;
        }
        self.last = Some(Instant::now());
        true
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

/// Redraws a section on a timer while it is on screen, so it can read the device again. Nothing
/// runs while the section is hidden or the app is in Network-only mode.
#[derive(Default)]
pub struct Ticker {
    pending: Rc<Cell<bool>>,
}

impl Ticker {
    pub fn schedule<T: 'static>(
        &self,
        section: ShellSection,
        every: Duration,
        cx: &mut Context<T>,
    ) {
        if self.pending.get() || !is_visible(section, cx) {
            return;
        }
        self.pending.set(true);
        let pending = self.pending.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(every).await;
            pending.set(false);
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }
}

/// Run a bridge call off the UI thread and hand the result to the panel that asked.
pub fn fetch<T: 'static, R: Send + 'static>(
    cx: &mut Context<T>,
    op: impl FnOnce(crate::bridge::SharedBridge) -> crate::bridge::BridgeResult<R> + Send + 'static,
    done: impl FnOnce(&mut T, crate::bridge::BridgeResult<R>, &mut Context<T>) + 'static,
) {
    let weak = cx.entity().downgrade();
    device_control::spawn(cx, op, move |result, cx| {
        let _ = weak.update(cx, |this, cx| {
            done(this, result, cx);
            cx.notify();
        });
    });
}

/// Like `fetch`, for calls that can take minutes: the call runs on a thread of its own.
pub fn fetch_long<T: 'static, R: Send + 'static>(
    cx: &mut Context<T>,
    op: impl FnOnce(crate::bridge::SharedBridge) -> crate::bridge::BridgeResult<R> + Send + 'static,
    done: impl FnOnce(&mut T, crate::bridge::BridgeResult<R>, &mut Context<T>) + 'static,
) {
    let weak = cx.entity().downgrade();
    device_control::spawn_long(cx, op, move |result, cx| {
        let _ = weak.update(cx, |this, cx| {
            done(this, result, cx);
            cx.notify();
        });
    });
}

/// Read the device's apps once when a section needs them and nothing has read them yet.
pub fn ensure_apps(device: &DeviceSummary, asked: &mut Option<String>, cx: &mut App) {
    let known = crate::store(cx)
        .read(cx)
        .device_installed_apps
        .contains_key(&device.id);
    if known || asked.as_deref() == Some(device.id.as_str()) {
        return;
    }
    *asked = Some(device.id.clone());
    let id = device.id.clone();
    cx.defer(move |cx| device_control::refresh_device(id, cx));
}

/// Menu button listing the device's apps, the ones the user installed first.
pub fn app_menu(
    id: &'static str,
    device_id: &str,
    current: Option<&str>,
    on_pick: impl Fn(String, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let apps: Vec<(String, String, bool)> = crate::store(cx)
        .read(cx)
        .device_installed_apps
        .get(device_id)
        .map(|apps| {
            let mut apps: Vec<_> = apps
                .iter()
                .map(|a| (a.bundle_id.clone(), a.name.clone(), a.user_installed))
                .collect();
            apps.sort_by(|a, b| {
                b.2.cmp(&a.2)
                    .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            });
            apps
        })
        .unwrap_or_default();
    let label = current.map_or_else(
        || "Pick an app".to_string(),
        |bundle| app_name(device_id, bundle, cx),
    );
    let current = current.map(str::to_string);
    let on_pick = Rc::new(on_pick);
    signal::picker(id, label, Some(IconName::AppWindow), cx)
        .dropdown_menu(move |mut menu, _, _| {
            let mut separated = !apps.iter().any(|(_, _, user)| *user);
            for (bundle, name, user) in &apps {
                if !*user && !separated {
                    menu = menu.separator();
                    separated = true;
                }
                let bundle = bundle.clone();
                let on_pick = on_pick.clone();
                let checked = current.as_deref() == Some(bundle.as_str());
                menu = menu.item(
                    PopupMenuItem::new(name.clone())
                        .checked(checked)
                        .on_click(move |_, _, cx| on_pick(bundle.clone(), cx)),
                );
            }
            menu
        })
        .into_any_element()
}

/// Vertically scrolling page container for a section.
#[must_use]
pub fn scroll_page(id: &'static str, palette: &StreamglassPalette) -> Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .bg(palette.bg.to_hsla())
}

/// What a section needs before it can show anything, explained in plain words.
pub enum Gate {
    Ready(DeviceSummary),
    Blocked(AnyElement),
}

/// Check that a device is picked, started and able to do `capability`.
pub fn gate(
    section: ShellSection,
    capability: Capability,
    palette: &StreamglassPalette,
    accent: &PlatformAccent,
    cx: &App,
) -> Gate {
    let glyph = super::sections::section_icon(section);
    let Some(device) = device_in_view(cx) else {
        return Gate::Blocked(
            signal::notice(
                glyph,
                "Pick a phone or simulator",
                "Choose an iPhone simulator or an Android device at the top left to use this section.",
                None,
                accent,
                palette,
            )
            .into_any_element(),
        );
    };
    if !device.supports(capability) {
        return Gate::Blocked(
            signal::notice(
                glyph,
                format!("{} can't do this yet", device.name),
                format!(
                    "{} isn't available for this kind of device.",
                    capability.label()
                ),
                None,
                accent,
                palette,
            )
            .into_any_element(),
        );
    }
    if !device.state.is_booted() {
        let id = device.id.clone();
        let can_boot = device.supports(Capability::Power);
        let running = crate::store(cx)
            .read(cx)
            .device_action_running
            .contains_key(&device.id);
        let action = can_boot.then(|| {
            SignalButton::new(SharedString::from(format!(
                "gate-boot-{}",
                section.as_str()
            )))
            .label(if running { "Starting" } else { "Start device" })
            .icon(IconName::Play)
            .primary()
            .accent(*accent)
            .enabled(!running)
            .on_click(move |_, _, cx| device_control::perform(id.clone(), DeviceAction::Boot, cx))
            .into_any_element()
        });
        return Gate::Blocked(
            signal::notice(
                glyph,
                format!("{} is not running", device.name),
                "Start the device to see this section.",
                action,
                accent,
                palette,
            )
            .into_any_element(),
        );
    }
    Gate::Ready(device)
}

/// A gated section page: the page header, then either the body or the reason it can't show.
pub fn gated_page(
    section: ShellSection,
    subtitle: Option<SharedString>,
    actions: Vec<AnyElement>,
    gate: Gate,
    body: impl FnOnce(DeviceSummary) -> Vec<AnyElement>,
    palette: &StreamglassPalette,
) -> gpui_kit::Div {
    let page = signal::page().child(signal::page_header(
        section.label(),
        subtitle.or_else(|| Some(section.summary().into())),
        actions,
        palette,
    ));
    match gate {
        Gate::Ready(device) => page.children(body(device)),
        Gate::Blocked(notice) => page.child(notice),
    }
}
