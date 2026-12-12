//! Sidebar (`App.tsx:525`, `F/DomainTree.tsx`, spec §3.A "Sidebar", §2.3).
//!
//! Pinned (default): `prefs.sidebar_width` (180–420, default 216) with the 5px splitter owned by
//! [`super::WorkbenchRoot`]. Unpinned: a 48px icon rail that expands to 216px over the table while
//! hovered.
//!
//! Sections: pin button · Library (All requests / SSE / Pinned with counts) · Paused (pending
//! gates) · Favorites · Applications (collapsible, pin on hover) · Devices (collapsible, `+`,
//! All devices, per-device Pin / Customize / Delete, inline label editor) · Domains tree (host →
//! two path levels, 40 busiest, lock, count, ⋮ host menu, hidden-domains footer) · sticky footer
//! (sidebar filter ⌘⇧F with Esc clear, TLS allowlist link).
//!
//! The domain tree is drawn with plain rows inside the single sidebar scroll area (the
//! gpui-component `Tree` owns its own scroll view, which would nest a second scroller); the data
//! comes from [`AppStore::domain_tree_items`] (`domain-tree.mjs` port).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, ClickEvent, Context,
    DismissEvent, Entity, Focusable as _, FontWeight, InteractiveElement as _, IntoElement,
    MouseButton, MouseDownEvent, ParentElement as _, Pixels, Point, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, anchored, deferred, div,
    ease_out_quint,
};

use super::common::{self, TooltipText as _, icon};
use crate::actions::{ClearSidebarFilter, OpenConnectDevice, contexts};
use crate::bridge::{SettingsSection, UtilityWindowRoute};
use crate::components::{
    GlassLayer, GlassRadius, GlassSpec, GlassStyle, fade_slide_down, glass, glass_capsule,
    glass_scope_begin, glass_scope_sweep,
};
use crate::overlays::walkthrough::{
    targets, unregister_walkthrough_targets, walkthrough_holds_sidebar, walkthrough_target,
};
use crate::prefs::{DEVICE_LABEL_NAME_MAX, DeviceIcon, DeviceLabel, FavoriteKind};
use crate::state::{
    ActiveOverlay, AppStore, DomainFilter, DomainNode, Library, StoreEvent, matches_sidebar,
};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, metrics, motion, radii, space, typography,
};

/// Default color of a new device label (`editDevice`).
pub const DEFAULT_DEVICE_COLOR: &str = "#7db3ff";

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

/// `appBadgeInitials`: first two letters/digits, upper-cased, `?` when none.
pub fn app_badge_initials(name: &str) -> String {
    let initials: String = name
        .trim()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .take(2)
        .collect();
    if initials.is_empty() {
        "?".into()
    } else {
        initials.to_uppercase()
    }
}

/// `appBadgeHue`: FNV-1a over code points, modulo 360.
pub fn app_badge_hue(key: &str) -> u32 {
    let mut hash: u32 = 2_166_136_261;
    for c in key.chars() {
        hash ^= c as u32;
        hash = hash.wrapping_mul(16_777_619);
    }
    hash % 360
}

/// Badge fill `hsl(hue 48% 36%)`.
pub fn app_badge_color(name: &str, id: &str) -> gpui_kit::Hsla {
    let hue = app_badge_hue(if id.is_empty() { name } else { id });
    gpui_kit::hsla(hue as f32 / 360., 0.48, 0.36, 1.)
}

/// Device icon from the label override or the traffic platform (`DeviceIcon`).
pub fn device_icon(label_icon: Option<DeviceIcon>, platform: &str) -> IconName {
    let name = match label_icon {
        Some(DeviceIcon::Android) => "android",
        Some(DeviceIcon::Ios) => "ios",
        Some(DeviceIcon::Mac) => "mac",
        Some(DeviceIcon::Generic) => "generic",
        _ => platform,
    };
    match name {
        "android" => IconName::Bot,
        "ios" => IconName::Smartphone,
        "mac" => IconName::Laptop,
        _ => IconName::Globe,
    }
}

/// Stable id of a domain row (`host + path`).
pub fn domain_node_id(node: &DomainNode) -> String {
    format!("{}{}", node.host, node.path.as_deref().unwrap_or(""))
}

/// Flatten the tree into visible rows (`(level, node)`), honoring expanded ids, plus the
/// "+N more paths" footnotes as `(level, None, more)`.
pub fn visible_domain_rows<'a>(
    nodes: &'a [DomainNode],
    expanded: &HashSet<String>,
) -> Vec<(usize, Option<&'a DomainNode>, usize)> {
    fn walk<'a>(
        nodes: &'a [DomainNode],
        level: usize,
        expanded: &HashSet<String>,
        out: &mut Vec<(usize, Option<&'a DomainNode>, usize)>,
    ) {
        for node in nodes {
            out.push((level, Some(node), 0));
            if !node.children.is_empty() && expanded.contains(&domain_node_id(node)) {
                walk(&node.children, level + 1, expanded, out);
                if node.more > 0 {
                    out.push((level + 1, None, node.more));
                }
            }
        }
    }
    let mut out = Vec::new();
    walk(nodes, 0, expanded, &mut out);
    out
}

/// Whether a domain row is the active domain filter.
pub fn domain_row_active(active: Option<&DomainFilter>, node: &DomainNode) -> bool {
    active.is_some_and(|a| a.host == node.host && a.path == node.path)
}

/// Note under the tree (`DomainTree.tsx`).
pub fn domain_tree_note(
    tree_empty: bool,
    visible_empty: bool,
    hidden_count: usize,
) -> Option<&'static str> {
    if tree_empty {
        Some(if hidden_count > 0 {
            "All domains are hidden."
        } else {
            "Hosts appear when they send traffic."
        })
    } else if visible_empty {
        Some("No matching domains.")
    } else {
        None
    }
}

/// Validated device label from the inline editor (`saveDeviceLabel`).
pub fn device_label_from_editor(name: &str, color: &str, icon: DeviceIcon) -> Option<DeviceLabel> {
    let label = DeviceLabel {
        name: name.trim().chars().take(DEVICE_LABEL_NAME_MAX).collect(),
        color: color.trim().to_ascii_lowercase(),
        icon,
    };
    label.is_valid().then_some(label)
}

/// `selectLibrary`: library + clear device and application. The device-first shell keeps its
/// device and app context.
pub fn select_library(store: &mut AppStore, library: Library) {
    store.filters.library = library;
    if !store.device_shell_enabled() {
        store.filters.device = None;
        store.filters.application = None;
    }
}

/// `selectDevice`: device (or all) + clear application, library back to all.
pub fn select_device(store: &mut AppStore, device: Option<String>) {
    if store.device_shell_enabled() {
        store.select_shell_device(device);
        return;
    }
    store.filters.device = device;
    store.filters.application = None;
    store.filters.library = Library::All;
}

/// `selectApplication`. The device-first shell keeps the device in view.
pub fn select_application(store: &mut AppStore, application: String) {
    store.filters.library = Library::All;
    if store.device_shell_enabled() {
        store.select_shell_app(Some(application));
        return;
    }
    store.filters.application = Some(application);
    store.filters.device = None;
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

struct DeviceEditor {
    device_id: String,
    name: Entity<InputState>,
    color: String,
    icon: DeviceIcon,
    error: Option<String>,
    /// Enter in the name field saves the label.
    _enter: Subscription,
}

pub struct Sidebar {
    store: Entity<AppStore>,
    filter: Entity<InputState>,
    domains_collapsed: bool,
    expanded: HashSet<String>,
    rail_hovered: bool,
    editor: Option<DeviceEditor>,
    domain_menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    app_icon_cache: HashMap<String, (String, Arc<gpui_kit::Image>)>,
    _subscriptions: Vec<Subscription>,
    /// Re-renders on window focus changes (glass is only used while the window is key).
    activation: Option<Subscription>,
}

impl Sidebar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter (⌘⇧F)"));
        let subscriptions = vec![
            cx.subscribe_in(
                &store,
                window,
                |this, store, event: &StoreEvent, window, cx| {
                    if !matches!(event, StoreEvent::Changed | StoreEvent::MenuStateChanged) {
                        return;
                    }
                    if this.editor.as_ref().is_some_and(|editor| {
                        !matches!(&store.read(cx).overlay, ActiveOverlay::CustomizeDevice { device_id } if device_id == &editor.device_id)
                    }) {
                        this.editor = None;
                    }
                    let editor_hidden = this.editor.as_ref().is_some_and(|editor| {
                        let state = store.read(cx);
                        state.prefs.sidebar_sections.devices
                            || !state.devices_rc().iter().any(|device| {
                                device.id == editor.device_id
                                    && matches_sidebar(&state.filters.sidebar_query, &[&state.device_display_name(&device.id), &device.id])
                            })
                    });
                    if editor_hidden {
                        this.close_editor(cx);
                    }
                    let query = store.read(cx).filters.sidebar_query.clone();
                    if this.filter.read(cx).value().as_ref() != query {
                        this.filter
                            .update(cx, |i, cx| i.set_value(query, window, cx));
                    }
                    cx.notify();
                },
            ),
            cx.subscribe_in(&filter, window, |_, input, event: &InputEvent, _, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    common::update_store(cx, false, |s, _| s.filters.sidebar_query = value);
                }
            }),
        ];
        Self {
            store,
            filter,
            domains_collapsed: false,
            expanded: HashSet::new(),
            rail_hovered: false,
            editor: None,
            domain_menu: None,
            app_icon_cache: HashMap::new(),
            _subscriptions: subscriptions,
            activation: None,
        }
    }

    /// ⌘⇧F.
    pub fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |i, cx| i.focus(window, cx));
    }

    /// Unpinned rail hover (driven by the root's pointer tracking so the overlay never flickers).
    pub fn set_rail_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.rail_hovered != hovered {
            self.rail_hovered = hovered;
            if !hovered && !self.store.read(cx).prefs.sidebar_pinned {
                self.close_editor(cx);
            }
            cx.notify();
        }
    }

    pub fn rail_hovered(&self) -> bool {
        self.rail_hovered
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): open the inline "Customize
    /// device" editor exactly as the row's pencil button does.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_open_editor(
        &mut self,
        device_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_editor(device_id, window, cx);
    }

    /// Screenshot-harness hook (feature `screenshot-harness` only): toggle a domain-tree row
    /// exactly as its twisty does.
    #[cfg(feature = "screenshot-harness")]
    pub fn harness_toggle_expanded(&mut self, id: String, cx: &mut Context<Self>) {
        self.toggle_expanded(id, cx);
    }

    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter
            .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        common::update_store(cx, false, |s, _| s.filters.sidebar_query.clear());
    }

    fn toggle_expanded(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.expanded.remove(&id) {
            self.expanded.insert(id);
        }
        cx.notify();
    }

    fn open_editor(&mut self, device_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let existing = self
            .store
            .read(cx)
            .prefs
            .device_labels
            .get(&device_id)
            .cloned();
        let label = existing.unwrap_or(DeviceLabel {
            name: String::new(),
            color: DEFAULT_DEVICE_COLOR.into(),
            icon: DeviceIcon::Auto,
        });
        let placeholder = device_id.clone();
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(placeholder)
                .default_value(label.name.clone())
        });
        name.update(cx, |i, cx| i.focus(window, cx));
        let enter = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.save_editor(false, cx);
            }
        });
        self.editor = Some(DeviceEditor {
            device_id: device_id.clone(),
            name,
            color: label.color,
            icon: label.icon,
            error: None,
            _enter: enter,
        });
        common::update_store(cx, true, |s, _| {
            s.overlay = ActiveOverlay::CustomizeDevice { device_id };
        });
        cx.notify();
    }

    fn close_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else {
            return;
        };
        common::update_store(cx, true, |s, _| {
            if matches!(&s.overlay, ActiveOverlay::CustomizeDevice { device_id } if device_id == &editor.device_id)
            {
                s.overlay = ActiveOverlay::None;
            }
        });
        cx.notify();
    }

    fn save_editor(&mut self, reset: bool, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.as_mut() else {
            return;
        };
        let id = editor.device_id.clone();
        if reset {
            common::update_store(cx, true, |s, _| {
                s.prefs.device_labels.remove(&id);
                s.save_prefs();
            });
            self.close_editor(cx);
        } else {
            let name = editor.name.read(cx).value().to_string();
            match device_label_from_editor(&name, &editor.color, editor.icon) {
                Some(label) => {
                    common::update_store(cx, true, |s, _| {
                        s.prefs.device_labels.insert(id, label);
                        s.save_prefs();
                    });
                    self.close_editor(cx);
                }
                None => {
                    editor.error =
                        Some("Use a name up to 80 characters and a #rrggbb color.".into())
                }
            }
        }
        cx.notify();
    }

    fn open_domain_menu(
        &mut self,
        host: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (busy, inspected, pinned) = {
            let s = self.store.read(cx);
            (
                s.busy,
                common::host_inspected(&s.snapshot.settings.settings.tls_domains, &host),
                s.prefs.favorites.contains(FavoriteKind::Domains, &host),
            )
        };
        let h = host.clone();
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let (focus, pin, hide, inspect, copy) =
                (h.clone(), h.clone(), h.clone(), h.clone(), h.clone());
            menu.min_w(px(200.))
                .item(
                    PopupMenuItem::new("Focus")
                        .icon(IconName::Crosshair)
                        .on_click(move |_, _, cx| {
                            let host = focus.clone();
                            common::update_store(cx, false, |s, _| {
                                s.filters.domain = Some(DomainFilter { host, path: None })
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(if pinned {
                        "Unpin from Favorites"
                    } else {
                        "Pin to Favorites"
                    })
                    .icon(if pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .on_click(move |_, _, cx| {
                        let host = pin.clone();
                        common::update_store(cx, false, |s, _| {
                            s.toggle_favorite(FavoriteKind::Domains, &host, &host)
                        });
                    }),
                )
                .item(PopupMenuItem::new("Hide").icon(IconName::EyeOff).on_click(
                    move |_, _, cx| {
                        let host = hide.clone();
                        common::update_store(cx, false, |s, _| s.set_domain_hidden(&host, true));
                    },
                ))
                .item(
                    PopupMenuItem::new(if inspected {
                        "SSL inspection on"
                    } else {
                        "Enable SSL inspection"
                    })
                    .icon(IconName::Lock)
                    .disabled(busy || inspected)
                    .on_click(move |_, _, cx| common::enable_tls_inspection(inspect.clone(), cx)),
                )
                .item(
                    PopupMenuItem::new("Copy host")
                        .icon(IconName::Copy)
                        .on_click(move |_, _, cx| {
                            common::copy_text(copy.clone(), &format!("Copied {copy}"), cx);
                        }),
                )
        });
        let subscription = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.domain_menu = None;
            common::update_store(cx, true, |s, _| {
                if matches!(s.overlay, ActiveOverlay::DomainMenu { .. }) {
                    s.overlay = ActiveOverlay::None;
                }
            });
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.domain_menu = Some((menu, position, subscription));
        common::update_store(cx, true, |s, _| {
            s.overlay = ActiveOverlay::DomainMenu { host }
        });
        cx.notify();
    }

    // --- row primitives -------------------------------------------------------------------

    fn heading(text: impl Into<SharedString>, palette: &StreamglassPalette) -> gpui_kit::Div {
        div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .mt(px(space::XL))
            .mb(px(space::XS))
            .px(px(space::MD))
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.muted.to_hsla())
            .child(text.into().to_uppercase())
    }

    fn collapsible_heading(
        id: &'static str,
        text: &'static str,
        open: bool,
        palette: &StreamglassPalette,
        on_toggle: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(space::XS))
            .mt(px(space::XL))
            .mb(px(space::XS))
            .px(px(space::XS))
            .cursor_pointer()
            .hover(|s| s.text_color(palette.text_secondary.to_hsla()))
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(palette.muted.to_hsla())
            .on_click(on_toggle)
            .child(
                icon(IconName::ChevronRight, 12., palette.muted).when(open, |i| {
                    i.rotate(gpui_kit::radians(std::f32::consts::FRAC_PI_2))
                }),
            )
            .child(text.to_uppercase())
    }

    /// A collapsible section body that eases in (reduced-motion safe) when its heading opens.
    fn reveal(id: &'static str, rows: Vec<AnyElement>) -> AnyElement {
        fade_slide_down(
            div().flex().flex_col().children(rows),
            id,
            space::XS,
            motion::MENU_IN_MS,
        )
        .into_any_element()
    }

    /// `nav-row` (min 28px, radius 7, `--selection` when selected).
    fn nav_row(
        id: impl Into<gpui_kit::ElementId>,
        selected: bool,
        palette: &StreamglassPalette,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        div()
            .id(id)
            .group("nav-row")
            .relative()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_h(px(metrics::NAV_ROW_MIN_HEIGHT))
            // 7 + the 1px transparent border below = 8, so icons align with section headings.
            // The border is always present so the drag-over highlight does not nudge the row.
            .px(px(space::MD - 1.0))
            .border_1()
            .border_color(Color::TRANSPARENT.to_hsla())
            .rounded(px(radii::SELECTED_ROW))
            .cursor_pointer()
            .text_color(
                if selected {
                    palette.selection_text
                } else {
                    palette.text_secondary
                }
                .to_hsla(),
            )
            .when_else(
                selected,
                |el| el.bg(palette.selection.to_hsla()),
                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
            )
    }

    fn count(value: usize, palette: &StreamglassPalette) -> impl IntoElement {
        div()
            .ml_auto()
            .flex_none()
            .text_size(px(11.))
            .text_color(palette.muted.to_hsla())
            .child(SharedString::from(value.to_string()))
    }

    fn row_action(
        id: impl Into<gpui_kit::ElementId>,
        glyph: IconName,
        label: impl Into<SharedString>,
        active: bool,
        palette: &StreamglassPalette,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .size(px(22.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(radii::BUTTON))
            .cursor_pointer()
            .hover(|s| s.bg(palette.hover.to_hsla()))
            .tooltip_text(label)
            .on_click(move |event, window, cx| {
                cx.stop_propagation();
                on_click(event, window, cx)
            })
            .child(icon(
                glyph,
                13.,
                if active {
                    palette.accent
                } else {
                    palette.text_secondary
                },
            ))
    }

    fn note(text: &'static str, palette: &StreamglassPalette) -> impl IntoElement {
        div()
            .px(px(space::MD))
            .py(px(space::XS))
            .text_size(px(11.))
            .text_color(palette.muted.to_hsla())
            .child(SharedString::from(text))
    }

    // --- sections -------------------------------------------------------------------------

    fn render_library(&self, palette: &StreamglassPalette, cx: &App) -> Vec<AnyElement> {
        let s = self.store.read(cx);
        let (all, sse, pinned, saved) = s.library_counts();
        let f = &s.filters;
        let unscoped = s.device_shell_enabled() || (f.application.is_none() && f.device.is_none());
        let rows = [
            (
                Library::All,
                IconName::Globe,
                all,
                f.library == Library::All && unscoped,
            ),
            (
                Library::Sse,
                IconName::Radio,
                sse,
                f.library == Library::Sse,
            ),
            (
                Library::Pinned,
                IconName::Pin,
                pinned,
                f.library == Library::Pinned,
            ),
            (
                Library::Saved,
                IconName::Bookmark,
                saved,
                f.library == Library::Saved,
            ),
        ];
        let mut out = vec![Self::heading("Library", palette).into_any_element()];
        let drop_accent = palette.accent.to_hsla();
        let drop_bg = palette.selection.to_hsla();
        for (library, glyph, count, selected) in rows {
            let can_drop = matches!(library, Library::Pinned | Library::Saved);
            out.push(
                Self::nav_row(("library", library as usize), selected, palette)
                    .when(can_drop, |el| {
                        el.drag_over::<common::DraggedCaptures>(move |style, _, _, _| {
                            style.bg(drop_bg).border_1().border_color(drop_accent)
                        })
                        .on_drop(
                            move |drag: &common::DraggedCaptures, _, cx| match library {
                                Library::Pinned => common::set_pinned(drag.ids.clone(), true, cx),
                                Library::Saved => common::set_saved(drag.ids.clone(), true, cx),
                                _ => {}
                            },
                        )
                    })
                    .on_click(move |_, _, cx| {
                        common::update_store(cx, true, |s, _| select_library(s, library))
                    })
                    .child(icon(
                        glyph,
                        metrics::ICON,
                        if selected {
                            palette.selection_icon
                        } else {
                            palette.text_secondary
                        },
                    ))
                    .child(SharedString::from(library.label()))
                    .child(Self::count(count, palette))
                    .into_any_element(),
            );
        }
        let pending = &s.snapshot.pending;
        if !pending.is_empty() {
            out.push(
                Self::heading("Paused", palette)
                    .child(
                        div()
                            .text_color(palette.q_warn.to_hsla())
                            .child(SharedString::from(pending.len().to_string())),
                    )
                    .into_any_element(),
            );
            for gate in pending {
                let record_id = gate.record_id.clone();
                let selected = s.selection.focused_id.as_deref() == Some(record_id.as_str());
                let url = gate
                    .url
                    .clone()
                    .or_else(|| {
                        gate.value
                            .get("url")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| format!("Flow {}", gate.record_id));
                out.push(
                    Self::nav_row(
                        SharedString::from(format!("paused-{}", gate.token)),
                        selected,
                        palette,
                    )
                    .tooltip_text(url.clone())
                    .on_click(move |_, _, cx| {
                        let id = record_id.clone();
                        common::update_store(cx, true, |s, _| {
                            s.update_table_selection(crate::state::SelectionInput::Only(id));
                        });
                    })
                    .child(icon(IconName::Pause, metrics::ICON, palette.q_warn))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(SharedString::from(url)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(10.))
                            .text_color(palette.muted.to_hsla())
                            .child(SharedString::from(gate.stage.clone())),
                    )
                    .into_any_element(),
                );
            }
        }
        out
    }

    fn render_favorites(&mut self, palette: &StreamglassPalette, cx: &App) -> Vec<AnyElement> {
        let (
            fav,
            query,
            apps,
            devices,
            selected_device,
            selected_app,
            selected_domain,
            device_labels,
            device_names,
        ) = {
            let s = self.store.read(cx);
            let fav = &s.prefs.favorites;
            if fav.is_empty() {
                return Vec::new();
            }
            let device_names: Vec<(String, String)> = fav
                .devices
                .iter()
                .map(|id| (id.clone(), s.device_display_name(id)))
                .collect();
            (
                fav.clone(),
                s.filters.sidebar_query.clone(),
                s.applications_rc(),
                s.devices_rc(),
                s.filters.device.clone(),
                s.filters.application.clone(),
                s.filters.domain.clone(),
                s.prefs.device_labels.clone(),
                device_names,
            )
        };
        let mut out = vec![Self::heading("Favorites", palette).into_any_element()];
        for app in fav
            .apps
            .iter()
            .filter(|a| matches_sidebar(&query, &[&a.name]))
        {
            let live = apps.iter().find(|a| a.id == app.id);
            let selected = selected_app.as_deref() == Some(app.id.as_str());
            let (id, name) = (app.id.clone(), app.name.clone());
            let (unpin_id, unpin_name) = (app.id.clone(), app.name.clone());
            out.push(
                Self::nav_row(
                    SharedString::from(format!("fav-app-{}", app.id)),
                    selected,
                    palette,
                )
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_application(s, id))
                })
                .child(app_icon(
                    &mut self.app_icon_cache,
                    &name,
                    &app.id,
                    live.and_then(|a| a.icon.as_deref()),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(name.clone())),
                )
                .child(Self::row_action(
                    SharedString::from(format!("fav-app-unpin-{}", app.id)),
                    IconName::PinOff,
                    format!("Unpin {name}"),
                    false,
                    palette,
                    move |_, _, cx| {
                        common::update_store(cx, false, |s, _| {
                            s.toggle_favorite(FavoriteKind::Apps, &unpin_id, &unpin_name)
                        })
                    },
                ))
                .into_any_element(),
            );
        }
        for (id, name) in &device_names {
            if !matches_sidebar(&query, &[name, id]) {
                continue;
            }
            let label = device_labels.get(id);
            let platform = devices
                .iter()
                .find(|d| &d.id == id)
                .map(|d| d.platform.as_str())
                .unwrap_or("generic");
            let tint = label
                .and_then(|l| Color::parse(&l.color))
                .unwrap_or(palette.text_secondary);
            let selected = selected_device.as_deref() == Some(id.as_str());
            let (select_id, unpin_id) = (id.clone(), id.clone());
            out.push(
                Self::nav_row(
                    SharedString::from(format!("fav-device-{id}")),
                    selected,
                    palette,
                )
                .tooltip_text(name.clone())
                .on_click(move |_, _, cx| {
                    let id = select_id.clone();
                    common::update_store(cx, true, |s, _| select_device(s, Some(id)))
                })
                .child(icon(
                    device_icon(label.map(|l| l.icon), platform),
                    metrics::ICON,
                    tint,
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(name.clone())),
                )
                .child(Self::row_action(
                    SharedString::from(format!("fav-device-unpin-{id}")),
                    IconName::PinOff,
                    format!("Unpin {name}"),
                    false,
                    palette,
                    move |_, _, cx| {
                        common::update_store(cx, false, |s, _| {
                            s.toggle_favorite(FavoriteKind::Devices, &unpin_id, &unpin_id)
                        })
                    },
                ))
                .into_any_element(),
            );
        }
        for host in fav.domains.iter().filter(|h| matches_sidebar(&query, &[h])) {
            let selected = selected_domain
                .as_ref()
                .is_some_and(|d| &d.host == host && d.path.is_none());
            let (select_host, unpin_host) = (host.clone(), host.clone());
            out.push(
                Self::nav_row(
                    SharedString::from(format!("fav-domain-{host}")),
                    selected,
                    palette,
                )
                .tooltip_text(host.clone())
                .on_click(move |_, _, cx| {
                    let host = select_host.clone();
                    common::update_store(cx, false, |s, _| {
                        s.filters.domain = Some(DomainFilter { host, path: None })
                    })
                })
                .child(icon(IconName::Globe, metrics::ICON, palette.text_secondary))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(host.clone())),
                )
                .child(Self::row_action(
                    SharedString::from(format!("fav-domain-unpin-{host}")),
                    IconName::PinOff,
                    format!("Unpin {host}"),
                    false,
                    palette,
                    move |_, _, cx| {
                        common::update_store(cx, false, |s, _| {
                            s.toggle_favorite(FavoriteKind::Domains, &unpin_host, &unpin_host)
                        })
                    },
                ))
                .into_any_element(),
            );
        }
        out
    }

    fn render_applications(&mut self, palette: &StreamglassPalette, cx: &App) -> Vec<AnyElement> {
        let open = !self.store.read(cx).prefs.sidebar_sections.applications;
        let mut out = vec![
            Self::collapsible_heading("apps-heading", "Applications", open, palette, |_, _, cx| {
                common::update_store(cx, false, |s, _| {
                    s.prefs.sidebar_sections.applications = !s.prefs.sidebar_sections.applications;
                    s.save_prefs();
                })
            })
            .into_any_element(),
        ];
        if !open {
            return out;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let (apps, query, selected_app, favorites) = {
            let s = self.store.read(cx);
            (
                s.applications_rc(),
                s.filters.sidebar_query.clone(),
                s.filters.application.clone(),
                s.prefs.favorites.clone(),
            )
        };
        for app in apps.iter().filter(|a| matches_sidebar(&query, &[&a.name])) {
            let selected = selected_app.as_deref() == Some(app.id.as_str());
            let pinned = favorites.contains(FavoriteKind::Apps, &app.id);
            let (id, pin_id, pin_name) = (app.id.clone(), app.id.clone(), app.name.clone());
            rows.push(
                Self::nav_row(
                    SharedString::from(format!("app-{}", app.id)),
                    selected,
                    palette,
                )
                .tooltip_text(app.name.clone())
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_application(s, id))
                })
                .child(app_icon(
                    &mut self.app_icon_cache,
                    &app.name,
                    &app.id,
                    app.icon.as_deref(),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(app.name.clone())),
                )
                // The count (with a small pin marker for favorites) gives way to the pin action
                // while the row is hovered.
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(px(space::XS))
                        .group_hover("nav-row", |s| s.invisible())
                        .when(pinned, |el| {
                            el.child(icon(IconName::Pin, 10., palette.accent))
                        })
                        .child(Self::count(app.count, palette)),
                )
                .child(
                    div()
                        .absolute()
                        .right(px(space::XS))
                        .invisible()
                        .group_hover("nav-row", |s| s.visible())
                        .child(Self::row_action(
                            SharedString::from(format!("app-pin-{}", app.id)),
                            IconName::Pin,
                            if pinned {
                                format!("Unpin {}", app.name)
                            } else {
                                format!("Pin {} to Favorites", app.name)
                            },
                            pinned,
                            palette,
                            move |_, _, cx| {
                                common::update_store(cx, false, |s, _| {
                                    s.toggle_favorite(FavoriteKind::Apps, &pin_id, &pin_name)
                                })
                            },
                        )),
                )
                .into_any_element(),
            );
        }
        if apps.is_empty() {
            rows.push(Self::note("No apps yet.", palette).into_any_element());
        } else if rows.is_empty() {
            rows.push(Self::note("No matching apps.", palette).into_any_element());
        }
        out.push(Self::reveal("sidebar-apps-body", rows));
        out
    }

    fn render_device_editor(
        &self,
        editor: &DeviceEditor,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let swatches = [
            DEFAULT_DEVICE_COLOR.to_string(),
            palette.highlight.blue.to_hex_string(),
            palette.highlight.green.to_hex_string(),
            palette.highlight.amber.to_hex_string(),
            palette.highlight.red.to_hex_string(),
            palette.highlight.purple.to_hex_string(),
        ];
        let field_label = |text: &'static str| {
            div()
                .text_size(px(10.))
                .text_color(palette.muted.to_hsla())
                .child(SharedString::from(text))
        };
        let card = div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .p(px(space::MD))
            .flex()
            .flex_col()
            .gap(px(space::SM))
            .rounded(px(radii::CALLOUT))
            .border_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.to_hsla())
            .text_size(px(11.))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.text.to_hsla())
                    .child(SharedString::from("Customize device")),
            )
            .child(
                div()
                    .min_w_0()
                    .text_color(palette.muted.to_hsla())
                    .truncate()
                    .child(SharedString::from(editor.device_id.clone())),
            )
            .child(field_label("Name"))
            .child(
                div()
                    .h(px(26.))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .px(px(6.))
                    .rounded(px(radii::INPUT))
                    .border_1()
                    .border_color(palette.line.to_hsla())
                    .bg(palette.input.to_hsla())
                    .child(Input::new(&editor.name).appearance(false).small()),
            )
            .child(field_label("Color"))
            .child(div().flex().flex_wrap().min_w_0().gap(px(5.)).children(
                swatches.into_iter().enumerate().map(|(ix, hex)| {
                    let selected = editor.color.eq_ignore_ascii_case(&hex);
                    let color = Color::parse(&hex).unwrap_or(palette.accent);
                    let swatch_tip = hex.clone();
                    div()
                        .id(("device-swatch", ix))
                        .flex_none()
                        .size(px(18.))
                        .rounded_full()
                        .cursor_pointer()
                        .tooltip_text(swatch_tip)
                        .hover(|s| s.border_color(palette.text_secondary.to_hsla()))
                        .bg(color.to_hsla())
                        .border_2()
                        .border_color(
                            if selected {
                                palette.text
                            } else {
                                Color::TRANSPARENT
                            }
                            .to_hsla(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(editor) = this.editor.as_mut() {
                                editor.color = hex.clone();
                            }
                            cx.notify();
                        }))
                }),
            ))
            .child(field_label("Icon"))
            .child(div().flex().flex_wrap().min_w_0().gap(px(4.)).children(
                DeviceIcon::ALL.into_iter().map(|choice| {
                    let selected = editor.icon == choice;
                    let text = match choice {
                        DeviceIcon::Auto => "Automatic",
                        other => other.label(),
                    };
                    div()
                        .id(("device-icon", choice as usize))
                        .flex_none()
                        .whitespace_nowrap()
                        .px(px(7.))
                        .py(px(2.))
                        .rounded_full()
                        .cursor_pointer()
                        .tooltip_text(choice.label())
                        .when_else(
                            selected,
                            |el| {
                                el.bg(palette.selection.to_hsla())
                                    .text_color(palette.selection_text.to_hsla())
                            },
                            |el| {
                                el.text_color(palette.text_secondary.to_hsla())
                                    .hover(|s| s.bg(palette.hover.to_hsla()))
                            },
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(editor) = this.editor.as_mut() {
                                editor.icon = choice;
                            }
                            cx.notify();
                        }))
                        .child(SharedString::from(text))
                }),
            ))
            .child(
                div()
                    .min_w_0()
                    .text_size(px(10.))
                    .text_color(palette.muted.to_hsla())
                    .child(SharedString::from("Saved on this Mac for this IP address.")),
            )
            .when_some(editor.error.clone(), |el, error| {
                el.child(
                    div()
                        .min_w_0()
                        .text_color(palette.danger.to_hsla())
                        .child(SharedString::from(error)),
                )
            })
            // Deterministic at every sidebar width (180-420px): the primary action takes its own
            // full-width row, `Reset` + `Cancel` share the row below and split it evenly, so
            // nothing can overflow or clip the card.
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .w_full()
                    .min_w_0()
                    .child(
                        text_button("device-save", "Save label", true, palette)
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| this.save_editor(false, cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(4.))
                            .w_full()
                            .min_w_0()
                            .child(
                                text_button("device-reset", "Reset", false, palette)
                                    .flex_1()
                                    .min_w(px(56.))
                                    .tooltip_text("Remove this device's custom label")
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.save_editor(true, cx)),
                                    ),
                            )
                            .child(
                                text_button("device-cancel", "Cancel", false, palette)
                                    .flex_1()
                                    .min_w(px(56.))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_editor(cx);
                                    })),
                            ),
                    ),
            );
        // The margins live on a wrapper: `fade_slide_down` animates the card's own top margin.
        div()
            .id("device-editor")
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, cx| this.close_editor(cx)))
            .min_w_0()
            .px(px(space::XS))
            .py(px(space::XS))
            .child(fade_slide_down(
                card,
                SharedString::from(format!("device-editor-{}", editor.device_id)),
                space::SM,
                motion::MENU_IN_MS,
            ))
            .into_any_element()
    }

    fn render_devices(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let open = !self.store.read(cx).prefs.sidebar_sections.devices;
        let mut out = vec![
            div()
                .flex()
                .items_center()
                .child(
                    Self::collapsible_heading(
                        "devices-heading",
                        "Devices",
                        open,
                        palette,
                        |_, _, cx| {
                            common::update_store(cx, false, |s, _| {
                                s.prefs.sidebar_sections.devices =
                                    !s.prefs.sidebar_sections.devices;
                                s.save_prefs();
                            })
                        },
                    )
                    .flex_1(),
                )
                // 12px: optically centers the 22px action on the 10px heading text (mt 16).
                .child(div().mt(px(space::LG)).child(Self::row_action(
                    "connect-device",
                    IconName::Plus,
                    "Connect a device",
                    false,
                    palette,
                    |_, window, cx| window.dispatch_action(Box::new(OpenConnectDevice), cx),
                )))
                .into_any_element(),
        ];
        if !open {
            return out;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let (
            devices,
            device_display_names,
            query,
            selected_device,
            all_selected,
            labels,
            favorites,
        ) = {
            let s = self.store.read(cx);
            let devices = s.devices_rc();
            let names: Vec<String> = devices
                .iter()
                .map(|d| s.device_display_name(&d.id))
                .collect();
            (
                devices,
                names,
                s.filters.sidebar_query.clone(),
                s.filters.device.clone(),
                s.filters.device.is_none() && s.filters.application.is_none(),
                s.prefs.device_labels.clone(),
                s.prefs.favorites.clone(),
            )
        };
        rows.push(
            Self::nav_row("all-devices", all_selected, palette)
                .on_click(|_, _, cx| common::update_store(cx, true, |s, _| select_device(s, None)))
                .child(icon(
                    IconName::Laptop,
                    metrics::ICON,
                    palette.text_secondary,
                ))
                .child(SharedString::from("All devices"))
                .into_any_element(),
        );
        let mut shown_devices = 0usize;
        for (device, name) in devices.iter().zip(device_display_names) {
            if !matches_sidebar(&query, &[&name, &device.id]) {
                continue;
            }
            shown_devices += 1;
            let label = labels.get(&device.id);
            let tint = label
                .and_then(|l| Color::parse(&l.color))
                .unwrap_or(palette.text_secondary);
            let selected = selected_device.as_deref() == Some(device.id.as_str());
            let pinned = favorites.contains(FavoriteKind::Devices, &device.id);
            let (select_id, pin_id, edit_id, delete_id) = (
                device.id.clone(),
                device.id.clone(),
                device.id.clone(),
                device.id.clone(),
            );
            let differs = name != device.id && !crate::state::is_loopback_device_id(&device.id);
            let effective_platform = if (device.platform.is_empty() || device.platform == "generic")
                && crate::state::is_loopback_device_id(&device.id)
            {
                "mac"
            } else {
                device.platform.as_str()
            };
            rows.push(
                Self::nav_row(
                    SharedString::from(format!("device-{}", device.id)),
                    selected,
                    palette,
                )
                .tooltip_text(format!(
                    "{name}{}",
                    if differs {
                        format!(" · {}", device.id)
                    } else {
                        String::new()
                    }
                ))
                .on_click(move |_, _, cx| {
                    let id = select_id.clone();
                    common::update_store(cx, true, |s, _| select_device(s, Some(id)))
                })
                .child(icon(
                    device_icon(label.map(|l| l.icon), effective_platform),
                    metrics::ICON,
                    tint,
                ))
                // One line only: the device id lives in the tooltip (`name · id`), so a labelled
                // device never repeats its IP underneath and keeps the full truncation budget.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(name.clone())),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .gap(px(space::XXS))
                        // A pinned device keeps its (accent) pin visible; edit and delete only
                        // appear on hover so they never read as permanent clutter.
                        .child(
                            div()
                                .when(!pinned, |el| el.invisible())
                                .group_hover("nav-row", |s| s.visible())
                                .child(Self::row_action(
                                    SharedString::from(format!("device-pin-{}", device.id)),
                                    IconName::Pin,
                                    if pinned {
                                        format!("Unpin {name}")
                                    } else {
                                        format!("Pin {name} to Favorites")
                                    },
                                    pinned,
                                    palette,
                                    move |_, _, cx| {
                                        common::update_store(cx, false, |s, _| {
                                            s.toggle_favorite(
                                                FavoriteKind::Devices,
                                                &pin_id,
                                                &pin_id,
                                            )
                                        })
                                    },
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(space::XXS))
                                .invisible()
                                .group_hover("nav-row", |s| s.visible())
                                .child(Self::row_action(
                                    SharedString::from(format!("device-edit-{}", device.id)),
                                    IconName::Pencil,
                                    format!("Customize {name}"),
                                    false,
                                    palette,
                                    cx.listener(move |this, _, window, cx| {
                                        this.open_editor(edit_id.clone(), window, cx)
                                    }),
                                ))
                                .child(Self::row_action(
                                    SharedString::from(format!("device-delete-{}", device.id)),
                                    IconName::Trash,
                                    format!("Delete {name} and its records"),
                                    false,
                                    palette,
                                    move |_, window, cx| {
                                        common::confirm_clear_captures(
                                            Some(delete_id.clone()),
                                            window,
                                            cx,
                                        )
                                    },
                                )),
                        ),
                )
                .into_any_element(),
            );
            if let Some(editor) = self.editor.as_ref().filter(|e| e.device_id == device.id) {
                rows.push(self.render_device_editor(editor, palette, cx));
            }
        }
        if devices.is_empty() {
            rows.push(Self::note("No devices yet.", palette).into_any_element());
        } else if shown_devices == 0 {
            rows.push(Self::note("No matching devices.", palette).into_any_element());
        }
        rows.push(
            div()
                .id("connect-device-button")
                .mx(px(space::MD))
                .mt(px(space::XS))
                .h(px(26.))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(space::SM))
                .rounded(px(radii::BUTTON))
                .border_1()
                .border_color(palette.line.to_hsla())
                .cursor_pointer()
                .text_size(px(11.))
                .text_color(palette.text_secondary.to_hsla())
                .hover(|s| s.bg(palette.hover.to_hsla()))
                .on_click(|_, window, cx| window.dispatch_action(Box::new(OpenConnectDevice), cx))
                .child(icon(IconName::Plus, 14., palette.text_secondary))
                .child(SharedString::from("Connect device"))
                .into_any_element(),
        );
        out.push(Self::reveal("sidebar-devices-body", rows));
        out
    }

    fn render_domains(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let collapsed = self.domains_collapsed;
        let mut out = vec![
            Self::collapsible_heading(
                "domains-heading",
                "Domains",
                !collapsed,
                palette,
                cx.listener(|this, _, _, cx| {
                    this.domains_collapsed = !this.domains_collapsed;
                    cx.notify();
                }),
            )
            .into_any_element(),
        ];
        if collapsed {
            return out;
        }
        let mut rows: Vec<AnyElement> = Vec::new();
        let (tree_empty, visible, hidden, active, domains) = {
            let s = self.store.read(cx);
            let (tree_empty, visible) = s.cached_domain_tree();
            let mut hidden: Vec<String> = s.prefs.hidden_domains.clone();
            hidden.sort();
            (
                tree_empty,
                visible,
                hidden,
                s.filters.domain.clone(),
                s.snapshot.settings.settings.tls_domains.clone(),
            )
        };
        for (level, node, more) in visible_domain_rows(&visible, &self.expanded) {
            let indent = 4. + level as f32 * 12.;
            let Some(node) = node else {
                rows.push(
                    div()
                        .pl(px(20. + indent))
                        .py(px(space::XXS))
                        .text_size(px(10.))
                        .text_color(palette.muted.to_hsla())
                        .child(SharedString::from(format!("+{more} more paths")))
                        .into_any_element(),
                );
                continue;
            };
            let id = domain_node_id(node);
            let is_host = node.path.is_none();
            let can_expand = !node.children.is_empty();
            let is_open = self.expanded.contains(&id);
            let selected = domain_row_active(active.as_ref(), node);
            let inspected = is_host && common::host_inspected(&domains, &node.host);
            let filter = node.filter();
            let toggle_id = id.clone();
            let menu_host = node.host.clone();
            let ctx_host = node.host.clone();
            rows.push(
                div()
                    .id(SharedString::from(format!("domain-{id}")))
                    .group("domain-row")
                    .flex()
                    .items_center()
                    .gap(px(space::XXS))
                    .min_h(px(metrics::DOMAIN_NODE_MIN_HEIGHT))
                    .pl(px(indent))
                    .pr(px(space::XS))
                    .rounded(px(radii::DOMAIN_NODE))
                    .text_size(px(11.5))
                    .text_color(
                        if selected {
                            palette.selection_text
                        } else {
                            palette.text_secondary
                        }
                        .to_hsla(),
                    )
                    .when_else(
                        selected,
                        |el| el.bg(palette.selection.to_hsla()),
                        |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                    )
                    .tooltip_text(format!(
                        "{} · {} request{}",
                        id,
                        node.count,
                        if node.count == 1 { "" } else { "s" }
                    ))
                    .when(is_host, |el| {
                        el.on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                this.open_domain_menu(ctx_host.clone(), event.position, window, cx)
                            }),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("twisty-{id}")))
                            .size(px(16.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .when(can_expand, |el| {
                                el.cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_expanded(toggle_id.clone(), cx)
                                    }))
                            })
                            .when(can_expand, |el| {
                                el.child(
                                    icon(IconName::ChevronRight, 11., palette.muted).when(
                                        is_open,
                                        |i| {
                                            i.rotate(gpui_kit::radians(std::f32::consts::FRAC_PI_2))
                                        },
                                    ),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("domain-label-{id}")))
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap(px(space::XS))
                            .cursor_pointer()
                            .on_click(move |_, _, cx| {
                                let filter = filter.clone();
                                common::update_store(cx, false, |s, _| {
                                    s.filters.domain = Some(filter)
                                })
                            })
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(node.label.clone())),
                            )
                            .when(
                                is_host && (inspected || node.encrypted.unwrap_or(0) > 0),
                                |el| {
                                    el.child(icon(
                                        IconName::Lock,
                                        11.,
                                        if inspected {
                                            palette.q_get
                                        } else {
                                            palette.muted
                                        },
                                    ))
                                },
                            )
                            .child(Self::count(node.count, palette)),
                    )
                    .when(is_host, |el| {
                        el.child(
                            div()
                                .invisible()
                                .group_hover("domain-row", |s| s.visible())
                                .child(Self::row_action(
                                    SharedString::from(format!("domain-actions-{id}")),
                                    IconName::EllipsisVertical,
                                    "More actions",
                                    false,
                                    palette,
                                    cx.listener(move |this, event: &ClickEvent, window, cx| {
                                        this.open_domain_menu(
                                            menu_host.clone(),
                                            event.position(),
                                            window,
                                            cx,
                                        )
                                    }),
                                )),
                        )
                    })
                    .into_any_element(),
            );
        }
        if let Some(note) = domain_tree_note(tree_empty, visible.is_empty(), hidden.len()) {
            rows.push(Self::note(note, palette).into_any_element());
        }
        if !hidden.is_empty() {
            rows.push(
                div()
                    .mt(px(space::MD))
                    .mx(px(space::XS))
                    .pt(px(space::SM))
                    .border_t_1()
                    .border_color(palette.line_subtle.to_hsla())
                    .text_size(px(11.))
                    .text_color(palette.muted.to_hsla())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .px(px(4.))
                            .child(div().flex_1().child(SharedString::from(format!(
                                "Hidden domains · {}",
                                hidden.len()
                            ))))
                            .child(
                                div()
                                    .id("restore-all-domains")
                                    .cursor_pointer()
                                    .text_color(palette.accent.to_hsla())
                                    .on_click(|_, _, cx| {
                                        common::update_store(cx, false, |s, _| {
                                            for host in s.prefs.hidden_domains.clone() {
                                                s.set_domain_hidden(&host, false);
                                            }
                                        })
                                    })
                                    .child(SharedString::from("Restore all")),
                            ),
                    )
                    .children(hidden.into_iter().map(|host| {
                        let restore = host.clone();
                        div()
                            .flex()
                            .items_center()
                            .px(px(4.))
                            .min_h(px(22.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(host.clone())),
                            )
                            .child(Self::row_action(
                                SharedString::from(format!("restore-{host}")),
                                IconName::Eye,
                                format!("Restore {host}"),
                                false,
                                palette,
                                move |_, _, cx| {
                                    common::update_store(cx, false, |s, _| {
                                        s.set_domain_hidden(&restore, false)
                                    })
                                },
                            ))
                    }))
                    .into_any_element(),
            );
        }
        out.push(Self::reveal("sidebar-domains-body", rows));
        out
    }

    fn render_footer(
        &self,
        palette: &StreamglassPalette,
        glass_active: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (query_empty, tls_count) = {
            let s = self.store.read(cx);
            (
                s.filters.sidebar_query.is_empty(),
                s.snapshot.settings.settings.tls_domains.len(),
            )
        };
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(space::XS))
            .p(px(space::MD))
            .border_t_1()
            .border_color(palette.line_subtle.to_hsla())
            // On the glass hover panel the footer stays clear so the material runs to the bottom.
            .when(!glass_active, |d| d.bg(palette.sidebar.to_hsla()))
            .child(
                div()
                    .id("sidebar-filter")
                    .key_context(contexts::SIDEBAR_FILTER)
                    .on_action(cx.listener(|this, _: &ClearSidebarFilter, window, cx| {
                        this.clear_filter(window, cx)
                    }))
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .px(px(space::LG))
                    .rounded_full()
                    .border_1()
                    .border_color(palette.line.to_hsla())
                    .bg(if glass_active {
                        palette.input.opacity(0.55)
                    } else {
                        palette.input
                    }
                    .to_hsla())
                    .child(icon(IconName::ListFilter, 13., palette.muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.filter).appearance(false).small()),
                    )
                    .when(!query_empty, |el| {
                        el.child(Self::row_action(
                            "clear-sidebar-filter",
                            IconName::X,
                            "Clear sidebar filter",
                            false,
                            palette,
                            cx.listener(|this, _, window, cx| this.clear_filter(window, cx)),
                        ))
                    }),
            )
            .child(
                div()
                    .id("tls-allowlist-link")
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .px(px(space::MD))
                    .rounded(px(radii::SELECTED_ROW))
                    .cursor_pointer()
                    .text_size(px(11.5))
                    .text_color(palette.text_secondary.to_hsla())
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .tooltip_text("Open HTTPS / TLS settings")
                    .on_click(|_, _, cx| {
                        common::route(
                            UtilityWindowRoute::Settings {
                                section: Some(SettingsSection::Tls),
                            },
                            cx,
                        )
                    })
                    .child(icon(IconName::ShieldCheck, 14., palette.text_secondary))
                    .child(SharedString::from("TLS allowlist"))
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .text_size(px(11.))
                            .text_color(palette.muted.to_hsla())
                            .child(SharedString::from(format!(
                                "{tls_count} domain{}",
                                if tls_count == 1 { "" } else { "s" }
                            )))
                            .child(icon(IconName::ChevronRight, 12., palette.muted)),
                    ),
            )
    }

    fn render_panel(
        &mut self,
        width: f32,
        palette: &StreamglassPalette,
        glass_active: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (pinned, shell) = {
            let s = self.store.read(cx);
            (s.prefs.sidebar_pinned, s.device_shell_enabled())
        };
        let mut body: Vec<AnyElement> = Vec::new();
        body.extend(self.render_library(palette, cx));
        body.extend(self.render_favorites(palette, cx));
        // The device-first shell picks the device and app in the title bar instead.
        if !shell {
            body.push(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .children(self.render_applications(palette, cx))
                    .child(walkthrough_target(targets::SIDEBAR_APPLICATIONS))
                    .into_any_element(),
            );
            body.push(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .children(self.render_devices(palette, cx))
                    .child(walkthrough_target(targets::SIDEBAR_DEVICES))
                    .into_any_element(),
            );
        }
        body.push(
            div()
                .relative()
                .flex()
                .flex_col()
                .children(self.render_domains(palette, cx))
                .child(walkthrough_target(targets::SIDEBAR_DOMAINS))
                .into_any_element(),
        );
        div()
            .w(px(width))
            .h_full()
            .flex()
            .flex_col()
            .when(!glass_active, |d| d.bg(palette.sidebar.to_hsla()))
            .text_size(px(typography::BASE))
            .child(
                div()
                    .id("sidebar-pin")
                    .flex_none()
                    .h(px(28.))
                    .mx(px(space::LG))
                    .mt(px(space::LG))
                    .flex()
                    .items_center()
                    .justify_end()
                    .cursor_pointer()
                    .tooltip_text(if pinned {
                        "Let the sidebar collapse"
                    } else {
                        "Keep the sidebar expanded"
                    })
                    .on_click(|_, _, cx| {
                        common::update_store(cx, false, |s, _| s.toggle_sidebar_pinned())
                    })
                    .child(
                        div()
                            .size(px(26.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BUTTON))
                            .when_else(
                                pinned,
                                |el| el.bg(palette.selection.to_hsla()),
                                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
                            )
                            .child(icon(
                                IconName::PanelLeft,
                                15.,
                                if pinned {
                                    palette.selection_icon
                                } else {
                                    palette.text_secondary
                                },
                            )),
                    ),
            )
            .child(
                div()
                    .id("sidebar-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(space::MD))
                    .pb(px(space::MD))
                    .children(body),
            )
            .child(self.render_footer(palette, glass_active, cx))
    }

    /// One 32px rail icon (`nav-row` collapsed): selected rows keep the live highlight.
    fn rail_item(
        id: impl Into<gpui_kit::ElementId>,
        selected: bool,
        tooltip: impl Into<SharedString>,
        palette: &StreamglassPalette,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        div()
            .id(id)
            .size(px(32.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(radii::SELECTED_ROW))
            .cursor_pointer()
            .when_else(
                selected,
                |el| el.bg(palette.selection.to_hsla()),
                |el| el.hover(|s| s.bg(palette.hover.to_hsla())),
            )
            .tooltip_text(tooltip)
    }

    /// The collapsed 48px rail, built from the same live data as the panel: panel toggle, library
    /// entries, applications, devices and the domain globe, with the active items highlighted.
    fn render_rail(&mut self, palette: &StreamglassPalette, cx: &App) -> impl IntoElement {
        let (
            library,
            apps,
            devices,
            device_names,
            labels,
            selected_app,
            selected_device,
            all_devices,
            domain_active,
        ) = {
            let s = self.store.read(cx);
            let f = &s.filters;
            let shell = s.device_shell_enabled();
            let devices = if shell { Rc::default() } else { s.devices_rc() };
            let names: Vec<String> = devices
                .iter()
                .map(|d| s.device_display_name(&d.id))
                .collect();
            (
                (
                    f.library,
                    shell || (f.application.is_none() && f.device.is_none()),
                ),
                if shell {
                    Rc::default()
                } else {
                    s.applications_rc()
                },
                devices,
                names,
                s.prefs.device_labels.clone(),
                f.application.clone(),
                f.device.clone(),
                f.device.is_none() && f.application.is_none(),
                f.domain.is_some(),
            )
        };
        let mut items: Vec<AnyElement> = Vec::new();
        items.push(
            Self::rail_item("rail-toggle", false, "Keep the sidebar expanded", palette)
                .on_click(|_, _, cx| {
                    common::update_store(cx, false, |s, _| s.toggle_sidebar_pinned())
                })
                .child(icon(IconName::PanelLeft, 15., palette.text_secondary))
                .into_any_element(),
        );
        let rule = || {
            div()
                .flex_none()
                .w(px(20.))
                .h(px(1.))
                .my(px(2.))
                .bg(palette.line_subtle.to_hsla())
                .into_any_element()
        };
        items.push(rule());
        let drop_accent = palette.accent.to_hsla();
        let drop_bg = palette.selection.to_hsla();
        for (entry, glyph) in [
            (Library::All, IconName::Globe),
            (Library::Sse, IconName::Radio),
            (Library::Pinned, IconName::Pin),
            (Library::Saved, IconName::Bookmark),
        ] {
            let selected = library.0 == entry && (entry != Library::All || library.1);
            let can_drop = matches!(entry, Library::Pinned | Library::Saved);
            items.push(
                Self::rail_item(
                    ("rail-library", entry as usize),
                    selected,
                    entry.label(),
                    palette,
                )
                .when(can_drop, |el| {
                    el.drag_over::<common::DraggedCaptures>(move |style, _, _, _| {
                        style.bg(drop_bg).border_1().border_color(drop_accent)
                    })
                    .on_drop(move |drag: &common::DraggedCaptures, _, cx| match entry {
                        Library::Pinned => common::set_pinned(drag.ids.clone(), true, cx),
                        Library::Saved => common::set_saved(drag.ids.clone(), true, cx),
                        _ => {}
                    })
                })
                .on_click(move |_, _, cx| {
                    common::update_store(cx, true, |s, _| select_library(s, entry))
                })
                .child(icon(
                    glyph,
                    metrics::ICON,
                    if selected {
                        palette.selection_icon
                    } else {
                        palette.text_secondary
                    },
                ))
                .into_any_element(),
            );
        }
        // Paused requests stay reachable from the collapsed rail: a warning-tinted entry that
        // jumps to the oldest one.
        let paused = {
            let s = self.store.read(cx);
            s.snapshot
                .pending
                .first()
                .map(|g| (s.snapshot.pending.len(), g.record_id.clone()))
        };
        if let Some((count, record_id)) = paused {
            items.push(
                Self::rail_item(
                    "rail-paused",
                    false,
                    format!(
                        "{count} paused request{} · click to review",
                        if count == 1 { "" } else { "s" }
                    ),
                    palette,
                )
                .on_click(move |_, _, cx| {
                    let id = record_id.clone();
                    common::update_store(cx, true, |s, _| {
                        s.update_table_selection(crate::state::SelectionInput::Only(id));
                    });
                })
                .child(icon(IconName::Pause, metrics::ICON, palette.q_warn))
                .into_any_element(),
            );
        }
        if !apps.is_empty() {
            items.push(rule());
        }
        for app in apps.iter() {
            let selected = selected_app.as_deref() == Some(app.id.as_str());
            let id = app.id.clone();
            items.push(
                Self::rail_item(
                    SharedString::from(format!("rail-app-{}", app.id)),
                    selected,
                    app.name.clone(),
                    palette,
                )
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_application(s, id))
                })
                .child(app_icon(
                    &mut self.app_icon_cache,
                    &app.name,
                    &app.id,
                    app.icon.as_deref(),
                ))
                .into_any_element(),
            );
        }
        // The device-first shell lists devices in the title-bar switcher instead.
        if !self.store.read(cx).device_shell_enabled() {
            items.push(rule());
            items.push(
                Self::rail_item("rail-all-devices", all_devices, "All devices", palette)
                    .on_click(|_, _, cx| {
                        common::update_store(cx, true, |s, _| select_device(s, None))
                    })
                    .child(icon(
                        IconName::Laptop,
                        metrics::ICON,
                        if all_devices {
                            palette.selection_icon
                        } else {
                            palette.text_secondary
                        },
                    ))
                    .into_any_element(),
            );
        }
        for (device, name) in devices.iter().zip(device_names) {
            let label = labels.get(&device.id);
            let tint = label
                .and_then(|l| Color::parse(&l.color))
                .unwrap_or(palette.text_secondary);
            let selected = selected_device.as_deref() == Some(device.id.as_str());
            let id = device.id.clone();
            let effective_platform = if (device.platform.is_empty() || device.platform == "generic")
                && crate::state::is_loopback_device_id(&device.id)
            {
                "mac"
            } else {
                device.platform.as_str()
            };
            items.push(
                Self::rail_item(
                    SharedString::from(format!("rail-device-{}", device.id)),
                    selected,
                    name,
                    palette,
                )
                .on_click(move |_, _, cx| {
                    let id = id.clone();
                    common::update_store(cx, true, |s, _| select_device(s, Some(id)))
                })
                .child(icon(
                    device_icon(label.map(|l| l.icon), effective_platform),
                    metrics::ICON,
                    tint,
                ))
                .into_any_element(),
            );
        }
        items.push(rule());
        items.push(
            Self::rail_item(
                "rail-domains",
                domain_active,
                "Domains · opens the sidebar",
                palette,
            )
            .on_click(|_, _, cx| {
                common::update_store(cx, false, |s, _| {
                    if !s.prefs.sidebar_pinned {
                        s.toggle_sidebar_pinned();
                    }
                })
            })
            .child(icon(
                IconName::Globe,
                metrics::ICON,
                if domain_active {
                    palette.selection_icon
                } else {
                    palette.text_secondary
                },
            ))
            .into_any_element(),
        );
        div()
            .id("sidebar-rail")
            .w(px(metrics::SIDEBAR_RAIL_WIDTH))
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(space::XS))
            .pt(px(space::LG))
            .pb(px(space::MD))
            .px(px(space::SM))
            .overflow_y_scroll()
            .bg(palette.sidebar.to_hsla())
            .children(items)
    }
}

fn text_button(
    id: &'static str,
    label: &'static str,
    primary: bool,
    palette: &StreamglassPalette,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .h(px(28.))
        .px(px(11.))
        .flex()
        .items_center()
        .justify_center()
        .min_w_0()
        .overflow_hidden()
        .whitespace_nowrap()
        .rounded(px(radii::BUTTON))
        .cursor_pointer()
        .text_size(px(11.5))
        .font_weight(FontWeight::MEDIUM)
        .when_else(
            primary,
            |el| {
                el.bg(palette.accent.to_hsla())
                    .text_color(palette.q_on_accent.to_hsla())
            },
            |el| {
                el.border_1()
                    .border_color(palette.line.to_hsla())
                    .text_color(palette.text_secondary.to_hsla())
                    .hover(|s| s.bg(palette.hover.to_hsla()))
            },
        )
        .child(SharedString::from(label))
}

/// Application icon: the engine's PNG data URL when present (cached per app ID), else the colored initials badge.
fn app_icon(
    cache: &mut HashMap<String, (String, Arc<gpui_kit::Image>)>,
    name: &str,
    id: &str,
    icon_data: Option<&str>,
) -> AnyElement {
    if let Some(data) = icon_data.and_then(|d| d.strip_prefix("data:image/png;base64,")) {
        let image = if let Some((cached_src, cached_img)) = cache.get(id)
            && cached_src == data
        {
            Some(Arc::clone(cached_img))
        } else if let Some(bytes) = decode_base64(data) {
            let img = Arc::new(gpui_kit::Image::from_bytes(
                gpui_kit::ImageFormat::Png,
                bytes,
            ));
            if !id.is_empty() {
                cache.insert(id.to_string(), (data.to_string(), Arc::clone(&img)));
            }
            Some(img)
        } else {
            None
        };
        if let Some(image) = image {
            return gpui_kit::img(image)
                .size(px(metrics::ICON))
                .rounded(px(radii::BADGE))
                .flex_none()
                .into_any_element();
        }
    }
    div()
        .size(px(metrics::ICON))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .rounded(px(radii::BADGE))
        .bg(app_badge_color(name, id))
        .text_color(gpui_kit::white())
        .text_size(px(8.))
        .font_weight(FontWeight::BOLD)
        .child(SharedString::from(app_badge_initials(name)))
        .into_any_element()
}

/// Minimal standard base64 decoder for engine-supplied PNG icons (no extra dependency).
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let trimmed: &[u8] = {
        let mut end = bytes.len();
        while end > 0 && bytes[end - 1] == b'=' {
            end -= 1;
        }
        &bytes[..end]
    };
    let mut out = Vec::with_capacity(trimmed.len() * 3 / 4);
    for chunk in trimmed.chunks(4) {
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= value(c)? << (18 - 6 * i);
        }
        let n = chunk.len();
        if n < 2 {
            return None;
        }
        out.push((acc >> 16) as u8);
        if n > 2 {
            out.push((acc >> 8) as u8);
        }
        if n > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

/// How far the hover panel's glass extends past the window's left edge (hides its left corners).
const HOVER_GLASS_BLEED: f32 = 16.0;

impl Render for Sidebar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let (pinned, width) = {
            let s = self.store.read(cx);
            (s.prefs.sidebar_pinned, s.prefs.sidebar_width)
        };
        let held = walkthrough_holds_sidebar(cx);
        let menu = self.domain_menu.as_ref().map(|(menu, position, _)| {
            deferred(
                anchored()
                    .position(*position)
                    .snap_to_window_with_margin(px(metrics::CONTEXT_MENU_VIEWPORT_MARGIN))
                    .child(menu.clone()),
            )
            .with_priority(2)
        });
        // AppKit renders glass in a non-key window with a lighter inactive look, which turned the
        // whole sidebar gray whenever another window had focus. So the hover panel uses glass
        // only while this window is key, and the flat fill otherwise.
        if self.activation.is_none() {
            self.activation = Some(cx.observe_window_activation(window, |_, _, cx| cx.notify()));
        }
        let glass_active = glass::is_active(cx) && window.is_window_active();
        let root = div()
            .id("sidebar")
            .relative()
            .h_full()
            .flex_none()
            .text_color(palette.text.to_hsla())
            .children(menu)
            .child(glass_scope_begin("sb"));
        if pinned || held {
            // The pinned sidebar stays a flat panel; only the floating hover panel uses glass.
            let panel = self.render_panel(width, &palette, false, cx);
            root.w(px(width))
                .child(panel)
                .child(glass_scope_sweep("sb"))
        } else if self.rail_hovered {
            let panel = self
                .render_panel(metrics::SIDEBAR_HOVER_WIDTH, &palette, glass_active, cx)
                .into_any_element();
            let rail = self.render_rail(&palette, cx).into_any_element();
            if glass_active {
                root.w(px(metrics::SIDEBAR_RAIL_WIDTH))
                    .child(rail)
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .h_full()
                            .w(px(metrics::SIDEBAR_HOVER_WIDTH))
                            .overflow_hidden()
                            .child(glass_capsule(
                                "sb-hover",
                                GlassSpec {
                                    style: GlassStyle::Sidebar,
                                    radius: GlassRadius::Fixed(10.0),
                                    tint: Some(palette.sidebar.opacity(0.58)),
                                    layer: GlassLayer::Chrome,
                                    scope: "sb",
                                    fallback_bg: palette.sidebar,
                                    fallback_border: None,
                                },
                                // The glass starts `HOVER_GLASS_BLEED` left of the window edge and
                                // the wrapper clips it, so only the right-hand corners are rounded.
                                // It tracks the wrapper's animated width so the right corners stay
                                // round while the panel slides open.
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left(px(-HOVER_GLASS_BLEED))
                                    .right_0()
                                    .pl(px(HOVER_GLASS_BLEED))
                                    .overflow_hidden()
                                    .occlude()
                                    .child(
                                        div()
                                            .h_full()
                                            .w(px(metrics::SIDEBAR_HOVER_WIDTH))
                                            .child(panel),
                                    ),
                            ))
                            .with_animation(
                                "sidebar-hover-expand",
                                Animation::new(Duration::from_millis(motion::SIDEBAR_MS))
                                    .with_easing(ease_out_quint()),
                                |el, d| {
                                    let w = metrics::SIDEBAR_RAIL_WIDTH
                                        + (metrics::SIDEBAR_HOVER_WIDTH
                                            - metrics::SIDEBAR_RAIL_WIDTH)
                                            * d;
                                    el.w(px(w)).opacity(0.6 + 0.4 * d)
                                },
                            ),
                    )
                    .child(glass_scope_sweep("sb"))
            } else {
                let shadow = common::menu_shadow(palette.menu_shadow);
                root.w(px(metrics::SIDEBAR_RAIL_WIDTH))
                    .child(rail)
                    .child(deferred(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .h_full()
                            .w(px(metrics::SIDEBAR_HOVER_WIDTH))
                            .overflow_hidden()
                            .shadow(shadow)
                            .occlude()
                            .child(panel)
                            .with_animation(
                                "sidebar-hover-expand",
                                Animation::new(Duration::from_millis(motion::SIDEBAR_MS))
                                    .with_easing(ease_out_quint()),
                                |el, d| {
                                    let w = metrics::SIDEBAR_RAIL_WIDTH
                                        + (metrics::SIDEBAR_HOVER_WIDTH
                                            - metrics::SIDEBAR_RAIL_WIDTH)
                                            * d;
                                    el.w(px(w)).opacity(0.6 + 0.4 * d)
                                },
                            ),
                    ))
                    .child(glass_scope_sweep("sb"))
            }
        } else {
            unregister_walkthrough_targets(
                &[
                    targets::SIDEBAR_DEVICES,
                    targets::SIDEBAR_APPLICATIONS,
                    targets::SIDEBAR_DOMAINS,
                ],
                cx,
            );
            let rail = self.render_rail(&palette, cx).into_any_element();
            root.w(px(metrics::SIDEBAR_RAIL_WIDTH))
                .child(rail)
                .child(glass_scope_sweep("sb"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(host: &str, path: Option<&str>, children: Vec<DomainNode>, more: usize) -> DomainNode {
        DomainNode {
            host: host.into(),
            path: path.map(str::to_string),
            label: path
                .map(|p| p.rsplit('/').next().unwrap_or(p).to_string())
                .unwrap_or_else(|| host.into()),
            count: 1,
            encrypted: path.is_none().then_some(0),
            children,
            more,
        }
    }

    #[test]
    fn app_badge_matches_renderer() {
        assert_eq!(app_badge_initials("  safari "), "SA");
        assert_eq!(app_badge_initials("--"), "?");
        assert_eq!(app_badge_initials("9to5 Mac"), "9T");
        // FNV-1a of "a": 0xe40c292c → 3826002220 % 360.
        assert_eq!(app_badge_hue("a"), 3_826_002_220 % 360);
        assert_eq!(app_badge_hue(""), 2_166_136_261 % 360);
    }

    #[test]
    fn device_icons_follow_label_then_platform() {
        assert_eq!(device_icon(None, "ios"), IconName::Smartphone);
        assert_eq!(
            device_icon(Some(DeviceIcon::Auto), "android"),
            IconName::Bot
        );
        assert_eq!(
            device_icon(Some(DeviceIcon::Mac), "android"),
            IconName::Laptop
        );
        assert_eq!(device_icon(None, "generic"), IconName::Globe);
    }

    #[test]
    fn domain_rows_expand_and_show_more_footnote() {
        let tree = vec![node(
            "api.example.test",
            None,
            vec![node(
                "api.example.test",
                Some("/v1"),
                vec![node("api.example.test", Some("/v1/users"), vec![], 0)],
                0,
            )],
            3,
        )];
        let mut expanded = HashSet::new();
        assert_eq!(visible_domain_rows(&tree, &expanded).len(), 1);
        expanded.insert("api.example.test".to_string());
        let rows = visible_domain_rows(&tree, &expanded);
        assert_eq!(rows.len(), 3, "host, /v1, +3 more");
        assert_eq!(rows[2], (1, None, 3));
        expanded.insert("api.example.test/v1".to_string());
        assert_eq!(visible_domain_rows(&tree, &expanded).len(), 4);
        let active = DomainFilter {
            host: "api.example.test".into(),
            path: Some("/v1".into()),
        };
        assert!(domain_row_active(Some(&active), &tree[0].children[0]));
        assert!(!domain_row_active(Some(&active), &tree[0]));
    }

    #[test]
    fn domain_notes() {
        assert_eq!(
            domain_tree_note(true, true, 0),
            Some("Hosts appear when they send traffic.")
        );
        assert_eq!(
            domain_tree_note(true, true, 2),
            Some("All domains are hidden.")
        );
        assert_eq!(
            domain_tree_note(false, true, 0),
            Some("No matching domains.")
        );
        assert_eq!(domain_tree_note(false, false, 0), None);
    }

    #[test]
    fn device_label_editor_validates() {
        let label = device_label_from_editor("  Pixel 9 ", "#7DB3FF", DeviceIcon::Android).unwrap();
        assert_eq!(label.name, "Pixel 9");
        assert_eq!(label.color, "#7db3ff");
        assert!(device_label_from_editor("x", "blue", DeviceIcon::Auto).is_none());
        assert_eq!(
            device_label_from_editor(&"n".repeat(200), "#000000", DeviceIcon::Auto)
                .unwrap()
                .name
                .len(),
            80
        );
    }

    #[test]
    fn selection_helpers_reset_other_scopes() {
        let mut store = AppStore::default();
        store.filters.library = Library::Pinned;
        select_application(&mut store, "app".into());
        assert_eq!(
            (store.filters.library, store.filters.device.as_deref()),
            (Library::All, None)
        );
        select_device(&mut store, Some("10.0.0.2".into()));
        assert!(store.filters.application.is_none());
        select_library(&mut store, Library::Sse);
        assert!(store.filters.device.is_none());
    }

    #[test]
    fn selection_helpers_keep_the_device_shell_context() {
        let mut store = AppStore::default();
        store.device_shell_override = Some(true);
        select_device(&mut store, Some("ios-simulator:ABC".into()));
        select_application(&mut store, "app".into());
        select_library(&mut store, Library::Pinned);
        assert_eq!(
            (
                store.filters.library,
                store.filters.device.as_deref(),
                store.filters.application.as_deref()
            ),
            (Library::Pinned, Some("ios-simulator:ABC"), Some("app"))
        );
        assert_eq!(
            store.prefs.device_shell.device.as_deref(),
            Some("ios-simulator:ABC")
        );
    }

    #[test]
    fn base64_decodes_png_payloads() {
        assert_eq!(decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(decode_base64("aGk=").unwrap(), b"hi");
        assert!(decode_base64("@@@@").is_none());
    }
}
