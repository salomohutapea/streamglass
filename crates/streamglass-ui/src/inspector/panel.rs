//! Read-only inspector panel and detached inspector window.
//!
//! Strictly read-only: data comes from [`AppStore`] and [`crate::bridge::UiBackendBridge`] read
//! methods (`get_record_detail` / `get_codecs` / `export_record`), code panes mount with
//! `.readonly(true)`, and breakpoint/script editing opens separate windows via
//! [`crate::request_route`]. The only writes are the TLS allowlist quick actions (validated by the
//! engine via `settings_update`) and user-confirmed file exports.

use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::base::TextSelection;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, AnyElement, App, AppContext as _, ClickEvent, ClipboardItem,
    Context, DispatchPhase, Div, DragMoveEvent, ElementId, Entity, FocusHandle, FontWeight, Image,
    ImageFormat, InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    ScrollEvent, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, Window, anchored, canvas, deferred, div, ease_out_quint,
    point,
};
use streamglass_core::{BodySide, CaptureRecord, PendingGate, SettingsUpdate, StateRow};

use super::code_view::{CodeViewer, CodeViewerEvent};
use super::http_structure::{self, ImagePreview, RequestStructure};
use super::http_view::MessageSide;
use super::{json_format, overview, sse_view, ui};
use crate::actions::{self, contexts};
use crate::bridge::{ExportKind, SettingsSection, SetupPage, Toast, UtilityWindowRoute};
use crate::components::{
    GlassSpec, HoverExpandTracker, expand_icon_button, expand_icon_button_glass,
    focus_ring_inset_shadow, focusable_button, glass, glass_capsule, glass_scope_begin,
    glass_scope_sweep, motion as ui_motion, window_drag_root, window_header_frame,
};
use crate::menu::MenuWindowRole;
use crate::overlays::walkthrough;
use crate::prefs::InspectorPosition;
use crate::state::{AppStore, InspectorTab, StoreEvent, row_device_id};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, ThemeMode, metrics, motion as theme_motion,
    radii, space, typography,
};

/// Key context of the inspector root.
pub const INSPECTOR_CONTEXT: &str = "StreamglassInspector";
/// Debounce for refetching a live record after engine updates.
const REFETCH_DEBOUNCE: Duration = Duration::from_millis(120);
/// How many times a capture the table still lists is re-read when the engine reports it missing.
const MISSING_DETAIL_RETRIES: u8 = 5;
/// Tabs shown on the left side when the inspector is docked below the traffic table.
pub const BELOW_LEFT_TABS: [InspectorTab; 2] = [InspectorTab::Overview, InspectorTab::Request];
/// Tabs shown on the right side when the inspector is docked below the traffic table.
pub const BELOW_RIGHT_TABS: [InspectorTab; 3] = [
    InspectorTab::Response,
    InspectorTab::Events,
    InspectorTab::Console,
];
const BELOW_SPLIT_DEFAULT: f32 = 0.5;
const BELOW_SPLIT_MIN_RATIO: f32 = 0.2;
const BELOW_SPLIT_MAX_RATIO: f32 = 0.8;
const BELOW_SPLIT_MIN_SIDE_PX: f32 = 220.0;
const BELOW_SPLIT_HANDLE_PX: f32 = 5.0;
const RIGHT_SPLIT_MIN_SIDE_PX: f32 = 140.0;

/// Parameter tabs inside the Proxyman-style Request pane (left in horizontal split, top in
/// vertical split).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestPaneTab {
    Overview,
    Headers,
    Query,
    #[default]
    Body,
    Cookies,
    Raw,
}

impl RequestPaneTab {
    /// Ordered tabs shown in the Request pane header bar.
    pub const ALL: [Self; 6] = [
        Self::Overview,
        Self::Headers,
        Self::Query,
        Self::Body,
        Self::Cookies,
        Self::Raw,
    ];

    /// Short display label in the pane header bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Headers => "Headers",
            Self::Query => "Query",
            Self::Body => "Body",
            Self::Cookies => "Cookies",
            Self::Raw => "Raw",
        }
    }
}

/// Parameter tabs inside the Proxyman-style Response pane (right in horizontal split, bottom in
/// vertical split).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResponsePaneTab {
    Headers,
    #[default]
    Body,
    SetCookie,
    Raw,
    Events,
    Console,
}

impl ResponsePaneTab {
    /// Ordered tabs shown in the Response pane header bar.
    pub const ALL: [Self; 6] = [
        Self::Headers,
        Self::Body,
        Self::SetCookie,
        Self::Raw,
        Self::Events,
        Self::Console,
    ];

    /// Short display label in the pane header bar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Headers => "Headers",
            Self::Body => "Body",
            Self::SetCookie => "Set-Cookie",
            Self::Raw => "Raw",
            Self::Events => "SSE",
            Self::Console => "Console",
        }
    }
}

#[derive(Clone, Copy)]
struct BelowSplitDrag;

/// Drag payload of the SSE list / detail splitter.
#[derive(Clone, Copy)]
pub(super) struct SseDetailDrag;

#[derive(Clone, Copy)]
struct RightSplitDrag;

pub(super) struct BelowSplitGhost;

impl Render for BelowSplitGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// Clamp the vertical split ratio when the inspector is docked on the right.
#[must_use]
pub fn clamp_right_split_ratio(ratio: f32, total_height: Option<f32>) -> f32 {
    if let Some(height) = total_height
        && height > BELOW_SPLIT_HANDLE_PX
    {
        let usable = height - BELOW_SPLIT_HANDLE_PX;
        let min_r = (RIGHT_SPLIT_MIN_SIDE_PX / usable).clamp(BELOW_SPLIT_MIN_RATIO, 0.45);
        let max_r = (1.0 - min_r).max(min_r);
        return ratio.clamp(min_r, max_r);
    }
    ratio.clamp(BELOW_SPLIT_MIN_RATIO, BELOW_SPLIT_MAX_RATIO)
}

/// Pixel height of the top Request pane in the right-docked vertical split layout.
#[must_use]
pub fn right_top_height_px(ratio: f32, total_height: f32) -> f32 {
    let usable = (total_height - BELOW_SPLIT_HANDLE_PX).max(0.0);
    (usable * clamp_right_split_ratio(ratio, Some(total_height))).round()
}

type PaneTabAction =
    Rc<dyn Fn(&mut InspectorPanel, &mut Window, &mut Context<InspectorPanel>) + 'static>;

struct PaneTabSpec {
    id: SharedString,
    label: &'static str,
    count: Option<usize>,
    active: bool,
    focus: FocusHandle,
    on_select: PaneTabAction,
}

/// Step `current` forward (`delta = 1`) or backward (`delta = -1`) through [`InspectorTab::ALL`],
/// wrapping at either end.
#[must_use]
pub fn cycle_inspector_tab(current: InspectorTab, delta: isize) -> InspectorTab {
    let len = InspectorTab::ALL.len() as isize;
    let index = InspectorTab::ALL
        .iter()
        .position(|tab| *tab == current)
        .unwrap_or(0) as isize;
    let next = (index + delta).rem_euclid(len) as usize;
    InspectorTab::ALL[next]
}

/// Color for the inspector's top summary status pill (`2xx` green, `3xx` blue, `4xx` amber,
/// `5xx` red, tunnels/pending muted).
#[must_use]
pub(super) fn summary_status_color(
    record: &CaptureRecord,
    palette: &StreamglassPalette,
) -> crate::theme::Color {
    if record.kind == "tunnel" {
        return palette.muted;
    }
    match record.status_code {
        Some(200..=299) => palette.q_ok,
        Some(300..=399) => palette.accent,
        Some(400..=499) => palette.q_warn,
        Some(500..=599) => palette.danger,
        _ => palette.muted,
    }
}

/// Short content-type badge shown at the right edge of the Response pane header bar.
#[must_use]
pub fn response_format_badge(record: &CaptureRecord) -> Option<&'static str> {
    if record.is_sse == Some(true) || !record.events.is_empty() {
        return Some("SSE");
    }
    let resp = record.response.as_ref()?;
    let ct = http_structure::header_value(&resp.headers, "content-type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ct.contains("json") {
        Some("JSON")
    } else if ct.contains("html") {
        Some("HTML")
    } else if ct.contains("xml") {
        Some("XML")
    } else if ct.contains("javascript") || ct.contains("ecmascript") {
        Some("JS")
    } else if ct.contains("css") {
        Some("CSS")
    } else if ct.starts_with("image/") {
        Some("IMAGE")
    } else if ct.contains("event-stream") {
        Some("SSE")
    } else if !resp.body.is_empty() {
        Some("PLAIN")
    } else {
        None
    }
}

/// Returns whether `tab` belongs to the left pane in the below-docked split layout.
#[must_use]
pub fn is_below_left_tab(tab: InspectorTab) -> bool {
    matches!(tab, InspectorTab::Overview | InspectorTab::Request)
}

/// Clamp the below-docked split ratio so neither pane collapses below [`BELOW_SPLIT_MIN_SIDE_PX`].
#[must_use]
pub fn clamp_below_split_ratio(ratio: f32, total_width: Option<f32>) -> f32 {
    if let Some(width) = total_width
        && width > BELOW_SPLIT_HANDLE_PX
    {
        let usable = width - BELOW_SPLIT_HANDLE_PX;
        let min_r = (BELOW_SPLIT_MIN_SIDE_PX / usable).clamp(BELOW_SPLIT_MIN_RATIO, 0.45);
        let max_r = (1.0 - min_r).max(min_r);
        return ratio.clamp(min_r, max_r);
    }
    ratio.clamp(BELOW_SPLIT_MIN_RATIO, BELOW_SPLIT_MAX_RATIO)
}

/// Pixel width of the left pane in the below-docked split layout.
#[must_use]
pub fn below_left_width_px(ratio: f32, total_width: f32) -> f32 {
    let usable = (total_width - BELOW_SPLIT_HANDLE_PX).max(0.0);
    (usable * clamp_below_split_ratio(ratio, Some(total_width))).round()
}

/// Structured/Raw body view (`ViewToggle`); Structured is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BodyMode {
    #[default]
    Structured,
    Raw,
}

/// `DecodedInspector` state (per record; a newer generation discards stale results).
#[derive(Default)]
pub(super) struct DecodeState {
    pub(super) generation: u64,
    pub(super) busy: bool,
    pub(super) error: Option<String>,
    pub(super) warning: Option<String>,
    pub(super) shown: bool,
    pub(super) _task: Option<Task<()>>,
}

/// SSE tab state: how many of the newest events are listed, which event the detail pane shows
/// (`None` follows the newest), and the one read-only viewer behind the detail pane.
pub(super) struct SseListState {
    pub(super) shown: usize,
    pub(super) selected: Option<usize>,
    /// Event index currently loaded into `detail`.
    pub(super) detail_index: Option<usize>,
    pub(super) detail: Option<Entity<CodeViewer>>,
}

impl Default for SseListState {
    fn default() -> Self {
        Self {
            shown: sse_view::PAGE,
            selected: None,
            detail_index: None,
            detail: None,
        }
    }
}

const IMAGE_CACHE_KEY_EDGE_BYTES: usize = 64;

/// Cache key for a decoded image preview: O(1) over large bodies by hashing only edge slices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ImageCacheKey {
    record_id: String,
    side: MessageSide,
    body_len: usize,
    edge_hash: u64,
}

/// Decoded, allowlisted response image for the current record.
pub(super) struct CachedImage {
    pub(super) key: ImageCacheKey,
    pub(super) preview: Option<(ImagePreview, Arc<Image>)>,
}

#[derive(PartialEq, Eq)]
struct InspectorSyncKey {
    record_id: Option<String>,
    rev: Option<u64>,
    pinned: Option<bool>,
    tab: InspectorTab,
    position: InspectorPosition,
    hidden: bool,
    pending_gate_token: Option<String>,
    tls_domains_hash: u64,
    device_label_hash: u64,
    theme: ThemeMode,
    detail_loaded: bool,
}

fn image_cache_key(
    record_id: &str,
    side: MessageSide,
    body_base64: &str,
    content_type: Option<&str>,
) -> ImageCacheKey {
    let bytes = body_base64.as_bytes();
    let mut hasher = DefaultHasher::new();
    content_type.hash(&mut hasher);
    if bytes.len() <= IMAGE_CACHE_KEY_EDGE_BYTES * 2 {
        bytes.hash(&mut hasher);
    } else {
        bytes[..IMAGE_CACHE_KEY_EDGE_BYTES].hash(&mut hasher);
        bytes[bytes.len() - IMAGE_CACHE_KEY_EDGE_BYTES..].hash(&mut hasher);
    }
    ImageCacheKey {
        record_id: record_id.to_string(),
        side,
        body_len: bytes.len(),
        edge_hash: hasher.finish(),
    }
}

/// Lazy-load state for one side's disk-spilled full body.
#[derive(Debug, Clone, Default)]
pub(super) struct FullBodyLoadState {
    pub(super) loading: bool,
    pub(super) loaded_text: Option<String>,
    pub(super) error: Option<String>,
}

/// The read-only inspector.
pub struct InspectorPanel {
    pub(super) store: Entity<AppStore>,
    /// `Some` in a detached window: the panel never follows the table selection.
    locked_id: Option<String>,
    pub(super) record_id: Option<String>,
    pub(super) record: Option<Arc<CaptureRecord>>,
    loaded_rev: Option<u64>,
    fetch_generation: u64,
    /// A newer revision arrived while a fetch was in flight; fetch again when it finishes.
    refetch_after_fetch: bool,
    /// Retries left when the engine briefly reports the selected capture as missing.
    missing_retries: u8,
    pub(super) load_error: Option<String>,
    local_tab: InspectorTab,
    request_tab: RequestPaneTab,
    response_tab: ResponsePaneTab,
    below_split_ratio: f32,
    below_split_dragging: bool,
    right_split_ratio: f32,
    right_split_dragging: bool,
    /// Height of the SSE detail pane after a drag; `None` splits evenly. Kept across records.
    pub(super) sse_detail_height: Option<f32>,
    pub(super) sse_detail_dragging: bool,
    scroll: [ScrollHandle; 5],
    request_tabs_scroll: ScrollHandle,
    response_tabs_scroll: ScrollHandle,
    request_tab_focus: [FocusHandle; RequestPaneTab::ALL.len()],
    response_tab_focus: [FocusHandle; ResponsePaneTab::ALL.len()],
    pub(super) request_mode: BodyMode,
    pub(super) response_mode: BodyMode,
    /// Disclosures the user opened (closed by default).
    open: HashSet<SharedString>,
    /// Disclosures the user closed (open by default, e.g. "SSE timeline").
    closed: HashSet<SharedString>,
    pub(super) request_body: Entity<CodeViewer>,
    pub(super) response_body: Entity<CodeViewer>,
    pub(super) decoded_body: Entity<CodeViewer>,
    pub(super) console: Entity<CodeViewer>,
    pub(super) hydrated_request: bool,
    pub(super) hydrated_response: bool,
    pub(super) hydrated_console: bool,
    pub(super) request_full_body: FullBodyLoadState,
    pub(super) response_full_body: FullBodyLoadState,
    pub(super) spilled_events_loading: bool,
    pub(super) spilled_events_loaded: bool,
    pub(super) spilled_events_error: Option<String>,
    pub(super) sse_list: SseListState,
    pub(super) decode: DecodeState,
    export_open: bool,
    /// Layout menu (Right / Below / Open in window) under the header's layout button.
    layout_open: bool,
    menu_focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    pub(super) busy: bool,
    pub(super) image: Option<CachedImage>,
    pub(super) request_structure: Option<(String, RequestStructure)>,
    pub(super) panel_width: Option<f32>,
    panel_origin_x: Option<f32>,
    panel_height: Option<f32>,
    panel_origin_y: Option<f32>,
    header_hover: HoverExpandTracker,
    record_epoch: u64,
    tab_epoch: u64,
    last_sync: Option<InspectorSyncKey>,
    _ticker: Option<Task<()>>,
    _reload: Option<Task<()>>,
    _fetch: Option<Task<()>>,
    _body_load_req: Option<Task<()>>,
    _body_load_resp: Option<Task<()>>,
    _events_load: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl InspectorPanel {
    /// Main-window inspector following `AppStore.selection.focused_id`.
    #[must_use]
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(None, window, cx)
    }

    /// Inspector locked to one capture (detached window body).
    #[must_use]
    pub fn locked(capture_id: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::build(Some(capture_id), window, cx)
    }

    fn build(locked_id: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let subscription = cx.subscribe_in(
            &store,
            window,
            |this, _, event: &StoreEvent, window, cx| match event {
                StoreEvent::RecordInvalidated(id)
                    if this.record_id.as_deref() == Some(id.as_str()) =>
                {
                    this.schedule_refetch(window, cx);
                }
                StoreEvent::Changed | StoreEvent::RecordInvalidated(_) => this.sync(window, cx),
                _ => {}
            },
        );
        let scroll: [ScrollHandle; 5] = Default::default();
        let viewer =
            |tab: InspectorTab, fill_pane: bool, window: &mut Window, cx: &mut Context<Self>| {
                let parent_scroll = scroll[Self::tab_index(tab)].clone();
                cx.new(|cx| {
                    let mut v = CodeViewer::new(window, cx);
                    v.set_parent_scroll(parent_scroll);
                    v.set_fill_pane(fill_pane);
                    v
                })
            };
        let request_body = viewer(InspectorTab::Request, true, window, cx);
        let response_body = viewer(InspectorTab::Response, true, window, cx);
        let decoded_body = viewer(InspectorTab::Response, false, window, cx);
        let console = viewer(InspectorTab::Console, false, window, cx);
        let mut subscriptions = vec![subscription];
        for (code, viewer_tab) in [
            (&request_body, InspectorTab::Request),
            (&response_body, InspectorTab::Response),
            (&decoded_body, InspectorTab::Response),
            (&console, InspectorTab::Console),
        ] {
            subscriptions.push(cx.subscribe_in(
                code,
                window,
                move |this, _, event: &CodeViewerEvent, _, cx| match event {
                    CodeViewerEvent::RevealMatch(bounds) => {
                        this.reveal_in_pane(viewer_tab, *bounds, cx)
                    }
                },
            ));
        }
        let mut this = Self {
            store,
            locked_id,
            record_id: None,
            record: None,
            loaded_rev: None,
            fetch_generation: 0,
            refetch_after_fetch: false,
            missing_retries: MISSING_DETAIL_RETRIES,
            load_error: None,
            local_tab: InspectorTab::Overview,
            request_tab: RequestPaneTab::Body,
            response_tab: ResponsePaneTab::Body,
            below_split_ratio: BELOW_SPLIT_DEFAULT,
            below_split_dragging: false,
            right_split_ratio: BELOW_SPLIT_DEFAULT,
            right_split_dragging: false,
            sse_detail_height: None,
            sse_detail_dragging: false,
            scroll,
            request_tabs_scroll: ScrollHandle::new(),
            response_tabs_scroll: ScrollHandle::new(),
            request_tab_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            response_tab_focus: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
            request_mode: BodyMode::Structured,
            response_mode: BodyMode::Structured,
            open: HashSet::new(),
            closed: HashSet::new(),
            request_body,
            response_body,
            decoded_body,
            console,
            hydrated_request: false,
            hydrated_response: false,
            hydrated_console: false,
            request_full_body: FullBodyLoadState::default(),
            response_full_body: FullBodyLoadState::default(),
            spilled_events_loading: false,
            spilled_events_loaded: false,
            spilled_events_error: None,
            sse_list: SseListState::default(),
            decode: DecodeState::default(),
            export_open: false,
            layout_open: false,
            menu_focus: cx.focus_handle(),
            return_focus: None,
            busy: false,
            image: None,
            request_structure: None,
            panel_width: None,
            panel_origin_x: None,
            panel_height: None,
            panel_origin_y: None,
            header_hover: HoverExpandTracker::calm(),
            record_epoch: 0,
            tab_epoch: 0,
            last_sync: None,
            _ticker: None,
            _reload: None,
            _fetch: None,
            _body_load_req: None,
            _body_load_resp: None,
            _events_load: None,
            _subscriptions: subscriptions,
        };
        this.sync(window, cx);
        this
    }

    /// Scroll the given tab's pane so a find match (window coordinates) sits inside the visible
    /// pane.
    fn reveal_in_pane(
        &mut self,
        tab: InspectorTab,
        target: gpui_kit::Bounds<gpui_kit::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let handle = &self.scroll[Self::tab_index(tab)];
        let view = handle.bounds();
        let view_top = f32::from(view.origin.y);
        let view_height = f32::from(view.size.height);
        if view_height <= 0.0 {
            return;
        }
        let margin = f32::from(px(24.0)).min(view_height / 4.0);
        let top = f32::from(target.origin.y);
        let bottom = top + f32::from(target.size.height);
        if top >= view_top + margin && bottom <= view_top + view_height - margin {
            return;
        }
        let mut offset = handle.offset();
        let max = f32::from(handle.max_offset().y).max(0.0);
        let desired_top = view_top + view_height * 0.35;
        let next = (f32::from(offset.y) - (top - desired_top)).clamp(-max, 0.0);
        offset.y = gpui_kit::px(next);
        handle.set_offset(offset);
        cx.notify();
    }

    /// The capture being inspected (locked ID or the focused table row).
    #[must_use]
    pub fn target_id(&self, cx: &App) -> Option<String> {
        self.locked_id
            .clone()
            .or_else(|| self.store.read(cx).selection.focused_id.clone())
    }

    /// Returns `true` when locked to a single capture inside a detached window.
    #[must_use]
    pub fn is_detached(&self) -> bool {
        self.locked_id.is_some()
    }

    pub(super) fn row<'a>(&self, store: &'a AppStore) -> Option<&'a StateRow> {
        store.row_by_id(self.record_id.as_deref()?)
    }

    /// Current tab (tunnels only have Overview).
    #[must_use]
    pub fn tab(&self, cx: &App) -> InspectorTab {
        if self.locked_id.is_some() {
            self.local_tab
        } else {
            self.store.read(cx).inspector_tab
        }
    }

    /// Returns `true` when the inspector should split horizontally (Left = Request, Right =
    /// Response): docked below the traffic table or in a detached inspector window.
    fn is_horizontal_split(&self, cx: &App) -> bool {
        self.is_detached()
            || self.store.read(cx).prefs.inspector_position == InspectorPosition::Below
    }

    fn apply_inspector_tab_to_panes(&mut self, tab: InspectorTab) {
        match tab {
            InspectorTab::Overview => self.request_tab = RequestPaneTab::Overview,
            InspectorTab::Request => {
                if self.request_tab == RequestPaneTab::Overview {
                    self.request_tab = RequestPaneTab::Body;
                }
            }
            InspectorTab::Response => {
                if matches!(
                    self.response_tab,
                    ResponsePaneTab::Events | ResponsePaneTab::Console
                ) {
                    self.response_tab = ResponsePaneTab::Body;
                }
            }
            InspectorTab::Events => self.response_tab = ResponsePaneTab::Events,
            InspectorTab::Console => self.response_tab = ResponsePaneTab::Console,
        }
    }

    /// Switches the active inspector tab (keyboard shortcuts / menu bar) and maps it to the
    /// corresponding Proxyman-style Request or Response parameter tab.
    pub fn select_tab(&mut self, tab: InspectorTab, window: &mut Window, cx: &mut Context<Self>) {
        self.layout_open = false;
        self.export_open = false;
        self.return_focus = None;
        self.apply_inspector_tab_to_panes(tab);
        if self.tab(cx) != tab {
            self.tab_epoch = self.tab_epoch.wrapping_add(1);
            if let Some(sync) = &mut self.last_sync {
                sync.tab = tab;
            }
        }
        if self.locked_id.is_some() {
            self.local_tab = tab;
            self.hydrate_active_tab(window, cx);
            cx.notify();
            return;
        }
        self.store.update(cx, |store, cx| {
            if store.inspector_tab != tab {
                store.inspector_tab = tab;
                cx.emit(StoreEvent::MenuStateChanged);
                cx.notify();
            }
        });
        self.hydrate_active_tab(window, cx);
        cx.notify();
    }

    fn cycle_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let next = cycle_inspector_tab(self.tab(cx), delta);
        self.select_tab(next, window, cx);
    }

    /// Switch the active parameter tab in the Request pane.
    pub fn select_request_tab(
        &mut self,
        tab: RequestPaneTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.layout_open = false;
        self.export_open = false;
        self.return_focus = None;
        if self.request_tab != tab {
            self.request_tab = tab;
            self.tab_epoch = self.tab_epoch.wrapping_add(1);
        }
        let mapped = match tab {
            RequestPaneTab::Overview => InspectorTab::Overview,
            _ => InspectorTab::Request,
        };
        if let Some(sync) = &mut self.last_sync {
            sync.tab = mapped;
        }
        if self.locked_id.is_some() {
            self.local_tab = mapped;
        } else {
            self.store.update(cx, |store, cx| {
                if store.inspector_tab != mapped {
                    store.inspector_tab = mapped;
                    cx.emit(StoreEvent::MenuStateChanged);
                }
            });
        }
        self.hydrate_active_tab(window, cx);
        cx.notify();
    }

    /// Switch the active parameter tab in the Response pane.
    pub fn select_response_tab(
        &mut self,
        tab: ResponsePaneTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.layout_open = false;
        self.export_open = false;
        self.return_focus = None;
        if self.response_tab != tab {
            self.response_tab = tab;
            self.tab_epoch = self.tab_epoch.wrapping_add(1);
        }
        let mapped = match tab {
            ResponsePaneTab::Events => InspectorTab::Events,
            ResponsePaneTab::Console => InspectorTab::Console,
            _ => InspectorTab::Response,
        };
        if let Some(sync) = &mut self.last_sync {
            sync.tab = mapped;
        }
        if self.locked_id.is_some() {
            self.local_tab = mapped;
        } else {
            self.store.update(cx, |store, cx| {
                if store.inspector_tab != mapped {
                    store.inspector_tab = mapped;
                    cx.emit(StoreEvent::MenuStateChanged);
                }
            });
        }
        self.hydrate_active_tab(window, cx);
        cx.notify();
    }

    fn on_below_split_move(
        &mut self,
        event: &DragMoveEvent<BelowSplitDrag>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(total_w) = self.panel_width.filter(|w| *w > BELOW_SPLIT_HANDLE_PX) else {
            return;
        };
        let origin_x = self.panel_origin_x.unwrap_or(0.0);
        let pointer_x = zoom::logical(event.event.position.x) - origin_x;
        let usable = (total_w - BELOW_SPLIT_HANDLE_PX).max(1.0);
        let next = clamp_below_split_ratio(pointer_x / usable, Some(total_w));
        self.below_split_dragging = true;
        if (next - self.below_split_ratio).abs() > 0.001 {
            self.below_split_ratio = next;
            cx.notify();
        }
    }

    fn on_right_split_move(
        &mut self,
        event: &DragMoveEvent<RightSplitDrag>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let header_h = self.header_height();
        let Some(total_h) = self
            .panel_height
            .map(|h| (h - header_h).max(0.0))
            .filter(|h| *h > BELOW_SPLIT_HANDLE_PX)
        else {
            return;
        };
        let origin_y = self.panel_origin_y.unwrap_or(0.0) + header_h;
        let pointer_y = zoom::logical(event.event.position.y) - origin_y;
        let usable = (total_h - BELOW_SPLIT_HANDLE_PX).max(1.0);
        let next = clamp_right_split_ratio(pointer_y / usable, Some(total_h));
        self.right_split_dragging = true;
        if (next - self.right_split_ratio).abs() > 0.001 {
            self.right_split_ratio = next;
            cx.notify();
        }
    }

    fn tab_index(tab: InspectorTab) -> usize {
        InspectorTab::ALL
            .iter()
            .position(|t| *t == tab)
            .unwrap_or(0)
    }

    // --- selection & loading ------------------------------------------------------------

    fn compute_sync_key(&self, cx: &App) -> InspectorSyncKey {
        let store = self.store.read(cx);
        let row = self.record_id.as_deref().and_then(|id| store.row_by_id(id));
        let rev = row.map(|r| r.rev);
        let pinned = row.map(|r| r.pinned);
        let tab = if self.locked_id.is_some() {
            self.local_tab
        } else {
            store.inspector_tab
        };
        let pending_gate_token = self.record_id.as_deref().and_then(|id| {
            store
                .snapshot
                .pending
                .iter()
                .find(|g| g.record_id == id)
                .map(|g| g.token.clone())
        });

        let mut tls_hasher = DefaultHasher::new();
        store
            .snapshot
            .settings
            .settings
            .tls_domains
            .hash(&mut tls_hasher);

        let mut dev_hasher = DefaultHasher::new();
        let dev_id = row.map(row_device_id).or_else(|| {
            self.record.as_deref().map(|r| {
                r.device_id
                    .as_deref()
                    .filter(|d| !d.is_empty())
                    .unwrap_or(&r.device)
            })
        });
        if let Some(dev_id) = dev_id {
            dev_id.hash(&mut dev_hasher);
            if let Some(lbl) = store.prefs.device_labels.get(dev_id) {
                lbl.name.hash(&mut dev_hasher);
            }
            if let Some(name) = store.device_names.get(dev_id) {
                name.hash(&mut dev_hasher);
            }
        }

        InspectorSyncKey {
            record_id: self.record_id.clone(),
            rev,
            pinned,
            tab,
            position: store.prefs.inspector_position,
            hidden: store.prefs.inspector_hidden,
            pending_gate_token,
            tls_domains_hash: tls_hasher.finish(),
            device_label_hash: dev_hasher.finish(),
            theme: store.prefs.theme,
            detail_loaded: self.record.is_some(),
        }
    }

    /// Follow the selection / row revision; reset per-record state on a new record.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let target = self.target_id(cx);
        if target != self.record_id {
            TextSelection::clear(window, cx);
            self.record_id = target.clone();
            self.record_epoch = self.record_epoch.wrapping_add(1);
            self.tab_epoch = self.tab_epoch.wrapping_add(1);
            self.reset_record_state(window, cx);
            if target.is_some() {
                self.fetch(window, cx);
            }
            self.last_sync = Some(self.compute_sync_key(cx));
            cx.notify();
            return;
        }
        let rev = target
            .as_deref()
            .and_then(|id| self.store.read(cx).row_by_id(id))
            .map(|r| r.rev);
        if target.is_some() && rev.is_some() && rev != self.loaded_rev {
            self.schedule_refetch(window, cx);
        }
        self.hydrate_active_tab(window, cx);
        let next = self.compute_sync_key(cx);
        if self.last_sync.as_ref() != Some(&next) {
            if self
                .last_sync
                .as_ref()
                .is_some_and(|prev| prev.tab != next.tab)
            {
                self.apply_inspector_tab_to_panes(next.tab);
                self.tab_epoch = self.tab_epoch.wrapping_add(1);
                self.hydrate_active_tab(window, cx);
            }
            self.last_sync = Some(next);
            cx.notify();
        }
    }

    fn reset_record_state(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record = None;
        self.loaded_rev = None;
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        self.refetch_after_fetch = false;
        self.missing_retries = MISSING_DETAIL_RETRIES;
        self.load_error = None;
        self.request_mode = BodyMode::Structured;
        self.response_mode = BodyMode::Structured;
        self.hydrated_request = false;
        self.hydrated_response = false;
        self.hydrated_console = false;
        self.request_full_body = FullBodyLoadState::default();
        self.response_full_body = FullBodyLoadState::default();
        self.spilled_events_loading = false;
        self.spilled_events_loaded = false;
        self.spilled_events_error = None;
        self.sse_list = SseListState::default();
        self.decode = DecodeState {
            generation: self.decode.generation + 1,
            ..DecodeState::default()
        };
        self.layout_open = false;
        self.export_open = false;
        self.return_focus = None;
        self.image = None;
        self.request_structure = None;
        self._reload = None;
        self._fetch = None;
        self._body_load_req = None;
        self._body_load_resp = None;
        self._events_load = None;
        self._ticker = None;
        self.request_body
            .update(cx, |viewer, cx| viewer.clear(window, cx));
        self.response_body
            .update(cx, |viewer, cx| viewer.clear(window, cx));
        self.decoded_body
            .update(cx, |viewer, cx| viewer.clear(window, cx));
        self.console
            .update(cx, |viewer, cx| viewer.clear(window, cx));
        for handle in &self.scroll {
            handle.set_offset(point(px(0.0), px(0.0)));
        }
        cx.notify();
    }

    fn schedule_refetch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self._reload.is_some() {
            return;
        }
        self._reload = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(REFETCH_DEBOUNCE).await;
            let _ = this.update_in(cx, |this, window, cx| {
                this._reload = None;
                this.fetch(window, cx);
            });
        }));
    }

    /// Read the detail through the store cache or asynchronously off the UI thread.
    fn fetch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.record_id.clone() else {
            return;
        };
        let rev = self.store.read(cx).row_by_id(&id).map(|r| r.rev);
        // Reuse the store's cached detail only on initial selection before any load/invalidation.
        let cached =
            (self.locked_id.is_none() && self.loaded_rev.is_none() && self.record.is_none())
                .then(|| self.store.read(cx).selected_capture_detail_arc())
                .flatten()
                .filter(|d| d.id == id);
        if let Some(detail) = cached {
            self.loaded_rev = rev;
            self.load_error = None;
            self.apply_record(detail, window, cx);
            self.last_sync = Some(self.compute_sync_key(cx));
            cx.notify();
            return;
        }

        // Never cancel an in-flight read for the same capture: while a capture keeps changing
        // (a long upload or download), restarting the read on every revision could leave the
        // inspector on "Loading…" indefinitely. Finish this read, then read again.
        if self._fetch.is_some() {
            self.refetch_after_fetch = true;
            return;
        }
        self.loaded_rev = rev;
        self.fetch_generation = self.fetch_generation.wrapping_add(1);
        let generation = self.fetch_generation;
        let bridge = crate::bridge(cx);
        let background = cx.background_executor().clone();
        let fetch_id = id.clone();
        self._fetch = Some(cx.spawn_in(window, async move |this, cx| {
            let result = background
                .spawn(async move { bridge.get_record_detail(fetch_id) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.fetch_generation != generation
                    || this.record_id.as_deref() != Some(id.as_str())
                {
                    return;
                }
                this._fetch = None;
                match result {
                    Ok(Some(record)) => {
                        this.load_error = None;
                        this.missing_retries = MISSING_DETAIL_RETRIES;
                        this.apply_record(Arc::new(record), window, cx);
                    }
                    Ok(None) => {
                        // The table can briefly list a capture the engine has not handed back
                        // yet (or just evicted). Retry a few times instead of showing
                        // "Loading…" until the user selects another row.
                        let listed = this.row(this.store.read(cx)).is_some();
                        if listed && this.missing_retries > 0 {
                            this.missing_retries -= 1;
                            this.loaded_rev = None;
                            this.schedule_refetch(window, cx);
                        } else if this.record.is_none() {
                            this.load_error = Some(if listed {
                                "Capture details are unavailable. Select the row again to retry."
                                    .to_string()
                            } else {
                                "This capture is no longer retained.".to_string()
                            });
                        }
                    }
                    Err(error) => this.load_error = Some(error.to_string()),
                }
                if std::mem::take(&mut this.refetch_after_fetch) {
                    this.fetch(window, cx);
                }
                this.last_sync = Some(this.compute_sync_key(cx));
                cx.notify();
            });
        }));
    }

    fn apply_record(
        &mut self,
        record: Arc<CaptureRecord>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hydrated_request = false;
        self.hydrated_response = false;
        self.hydrated_console = false;
        self.request_structure = None;
        if self.locked_id.is_none() {
            let detail = Arc::clone(&record);
            self.store
                .update(cx, |store, _| store.set_record_detail_arc(Some(detail)));
        }
        let live = sse_view::is_live(self.row(self.store.read(cx)), &record);
        self.record = Some(record);
        self.hydrate_active_tab(window, cx);
        self.set_live_ticker(live, window, cx);
    }

    /// Populate heavy viewers (`CodeViewer`, decoded image preview, structured form/cookie parse)
    /// lazily for both active panes (Request + Response).
    fn hydrate_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.record.clone() else {
            return;
        };
        if record.kind == "tunnel" {
            return;
        }
        match self.request_tab {
            RequestPaneTab::Body | RequestPaneTab::Query | RequestPaneTab::Cookies => {
                self.hydrate_tab(&record, InspectorTab::Request, window, cx);
            }
            RequestPaneTab::Overview | RequestPaneTab::Headers | RequestPaneTab::Raw => {}
        }
        match self.response_tab {
            ResponsePaneTab::Body => {
                self.hydrate_tab(&record, InspectorTab::Response, window, cx);
            }
            ResponsePaneTab::Console => {
                self.hydrate_tab(&record, InspectorTab::Console, window, cx);
            }
            ResponsePaneTab::Headers
            | ResponsePaneTab::SetCookie
            | ResponsePaneTab::Raw
            | ResponsePaneTab::Events => {}
        }
    }

    /// Lazily load a disk-spilled request or response body on the background executor.
    pub(super) fn load_full_body_for_side(
        &mut self,
        side: BodySide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(record) = self.record.clone() else {
            return;
        };
        let state = match side {
            BodySide::Request => &mut self.request_full_body,
            BodySide::Response => &mut self.response_full_body,
        };
        if state.loading || state.loaded_text.is_some() {
            return;
        }
        state.loading = true;
        state.error = None;
        let id = record.id.clone();
        let content_type = match side {
            BodySide::Request => record
                .request
                .as_ref()
                .and_then(|r| http_structure::header_value(&r.headers, "content-type"))
                .map(str::to_string),
            BodySide::Response => record
                .response
                .as_ref()
                .and_then(|r| http_structure::header_value(&r.headers, "content-type"))
                .map(str::to_string),
        };
        let bridge = crate::bridge(cx);
        let bg = cx.background_executor().clone();
        cx.notify();
        let task = cx.spawn_in(window, async move |this, cx| {
            let id_bg = id.clone();
            let result = bg
                .spawn(async move { bridge.load_full_body(id_bg, side) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.record_id.as_deref() != Some(id.as_str()) {
                    return;
                }
                match side {
                    BodySide::Request => {
                        this.request_full_body.loading = false;
                        match result {
                            Ok(text) => {
                                this.request_body.update(cx, |v, cx| {
                                    v.show_body_with_preview(
                                        Some(&text),
                                        None,
                                        false,
                                        content_type.as_deref(),
                                        window,
                                        cx,
                                    )
                                });
                                this.request_full_body.loaded_text = Some(text);
                            }
                            Err(err) => {
                                this.request_full_body.error = Some(err.to_string());
                            }
                        }
                    }
                    BodySide::Response => {
                        this.response_full_body.loading = false;
                        match result {
                            Ok(text) => {
                                this.response_body.update(cx, |v, cx| {
                                    v.show_body_with_preview(
                                        Some(&text),
                                        None,
                                        false,
                                        content_type.as_deref(),
                                        window,
                                        cx,
                                    )
                                });
                                this.response_full_body.loaded_text = Some(text);
                            }
                            Err(err) => {
                                this.response_full_body.error = Some(err.to_string());
                            }
                        }
                    }
                }
                cx.notify();
            });
        });
        match side {
            BodySide::Request => self._body_load_req = Some(task),
            BodySide::Response => self._body_load_resp = Some(task),
        }
    }

    /// Lazily load all SSE events (in-memory plus spilled NDJSON) on the background executor.
    pub(super) fn load_spilled_events(&mut self, cx: &mut Context<Self>) {
        let Some(record) = self.record.clone() else {
            return;
        };
        if self.spilled_events_loading || self.spilled_events_loaded {
            return;
        }
        self.spilled_events_loading = true;
        self.spilled_events_error = None;
        let id = record.id.clone();
        let bridge = crate::bridge(cx);
        let bg = cx.background_executor().clone();
        cx.notify();
        self._events_load = Some(cx.spawn(async move |this, cx| {
            let id_bg = id.clone();
            let result = bg.spawn(async move { bridge.load_all_events(id_bg) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.record_id.as_deref() != Some(id.as_str()) {
                    return;
                }
                this.spilled_events_loading = false;
                match result {
                    Ok(all_events) => {
                        if let Some(rec) = this.record.as_mut() {
                            Arc::make_mut(rec).events = all_events;
                        }
                        this.spilled_events_loaded = true;
                    }
                    Err(err) => {
                        this.spilled_events_error = Some(err.to_string());
                    }
                }
                cx.notify();
            });
        }));
    }

    fn hydrate_tab(
        &mut self,
        record: &Arc<CaptureRecord>,
        tab: InspectorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match tab {
            InspectorTab::Request if !self.hydrated_request => {
                if let Some(request) = &record.request {
                    let content_type =
                        http_structure::header_value(&request.headers, "content-type")
                            .map(str::to_string);
                    let unavailable = request.body_unavailable.unwrap_or(false);
                    if let Some(loaded) = self.request_full_body.loaded_text.as_deref() {
                        self.request_body.update(cx, |v, cx| {
                            v.show_body_with_preview(
                                Some(loaded),
                                None,
                                false,
                                content_type.as_deref(),
                                window,
                                cx,
                            )
                        });
                    } else {
                        let body = &request.body;
                        let preview = request.body_preview.as_deref();
                        self.request_body.update(cx, |v, cx| {
                            v.show_body_with_preview(
                                Some(body),
                                preview,
                                unavailable,
                                content_type.as_deref(),
                                window,
                                cx,
                            )
                        });
                    }
                    let structure = http_structure::request_structure(request, &record.url);
                    self.request_structure = Some((record.id.clone(), structure));
                } else {
                    self.request_body
                        .update(cx, |v, cx| v.show_body(None, false, None, window, cx));
                    self.request_structure = None;
                }
                self.hydrated_request = true;
            }
            InspectorTab::Response if !self.hydrated_response => {
                if let Some(response) = &record.response {
                    let content_type =
                        http_structure::header_value(&response.headers, "content-type")
                            .map(str::to_string);
                    let unavailable = response.body_unavailable.unwrap_or(false);
                    if let Some(loaded) = self.response_full_body.loaded_text.as_deref() {
                        self.response_body.update(cx, |v, cx| {
                            v.show_body_with_preview(
                                Some(loaded),
                                None,
                                false,
                                content_type.as_deref(),
                                window,
                                cx,
                            )
                        });
                    } else {
                        let body = &response.body;
                        let preview = response.body_preview.as_deref();
                        self.response_body.update(cx, |v, cx| {
                            v.show_body_with_preview(
                                Some(body),
                                preview,
                                unavailable,
                                content_type.as_deref(),
                                window,
                                cx,
                            )
                        });
                    }
                    let key = image_cache_key(
                        &record.id,
                        MessageSide::Response,
                        &response.body_base64,
                        content_type.as_deref(),
                    );
                    if self.image.as_ref().map(|i| &i.key) != Some(&key) {
                        let preview = http_structure::image_preview(response).map(|preview| {
                            let format = match preview.mime {
                                "image/png" => ImageFormat::Png,
                                "image/jpeg" => ImageFormat::Jpeg,
                                "image/gif" => ImageFormat::Gif,
                                "image/webp" => ImageFormat::Webp,
                                _ => ImageFormat::Svg,
                            };
                            let image = Arc::new(Image::from_bytes(format, preview.bytes.clone()));
                            (preview, image)
                        });
                        self.image = Some(CachedImage { key, preview });
                    }
                } else {
                    self.response_body
                        .update(cx, |v, cx| v.show_body(None, false, None, window, cx));
                    self.image = None;
                }
                self.hydrated_response = true;
            }
            InspectorTab::Console if !self.hydrated_console => {
                match record.logs.as_ref().filter(|logs| !logs.is_empty()) {
                    Some(logs) => {
                        let document = json_format::prepare_json_value(&serde_json::Value::Array(
                            logs.clone(),
                        ));
                        self.console.update(cx, |v, cx| {
                            v.show_document(document, Some("application/json"), window, cx)
                        });
                    }
                    None => self
                        .console
                        .update(cx, |v, cx| v.show_body(None, false, None, window, cx)),
                }
                self.hydrated_console = true;
            }
            _ => {}
        }
    }

    /// The live SSE strip shows "Idle N" that ticks once a second.
    fn set_live_ticker(&mut self, live: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !live {
            self._ticker = None;
            return;
        }
        if self._ticker.is_some() {
            return;
        }
        self._ticker = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        }));
    }

    /// Detail for rendering: the fetched record, else a stand-in built from the row so the
    /// summary and Overview appear immediately.
    fn display_record(&self, cx: &App) -> Option<Arc<CaptureRecord>> {
        if let Some(record) = &self.record {
            return Some(Arc::clone(record));
        }
        self.row(self.store.read(cx))
            .map(|r| Arc::new(record_from_row(r)))
    }

    fn pending_gate(&self, cx: &App) -> Option<PendingGate> {
        let id = self.record_id.as_deref()?;
        self.store
            .read(cx)
            .snapshot
            .pending
            .iter()
            .find(|g| g.record_id == id)
            .cloned()
    }

    // --- disclosures ----------------------------------------------------------------------

    pub(super) fn is_open(&self, key: &str, default_open: bool) -> bool {
        if default_open {
            !self.closed.contains(key)
        } else {
            self.open.contains(key)
        }
    }

    pub(super) fn toggle(&mut self, key: SharedString, default_open: bool, cx: &mut Context<Self>) {
        let set = if default_open {
            &mut self.closed
        } else {
            &mut self.open
        };
        if !set.remove(&key) {
            set.insert(key);
        }
        cx.notify();
    }

    // --- header actions -------------------------------------------------------------------

    fn choose_position(&mut self, position: InspectorPosition, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.choose_inspector_position(position);
            cx.emit(StoreEvent::MenuStateChanged);
            cx.notify();
        });
    }

    fn detach(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.record_id.clone() {
            crate::request_route(UtilityWindowRoute::DetachedInspector { record_id: id }, cx);
        }
    }

    fn report_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.action_error = Some(message);
            cx.notify();
        });
    }

    pub(super) fn toast(&mut self, message: String, cx: &mut Context<Self>) {
        self.store.update(cx, |store, cx| {
            store.push_toast(Toast::new(message), None);
            cx.notify();
        });
    }

    /// Export the record (Export cURL / request / response / SSE stream) to a chosen file.
    fn export(&mut self, kind: ExportKind, window: &mut Window, cx: &mut Context<Self>) {
        self.layout_open = false;
        self.export_open = false;
        self.return_focus = None;
        let Some(record) = self.display_record(cx) else {
            return;
        };
        if record.kind == "tunnel" || record.is_encrypted.unwrap_or(false) {
            return;
        }
        let bridge = crate::bridge(cx);
        let id = record.id.clone();
        cx.spawn_in(window, async move |this, cx| {
            let background = cx.background_executor().clone();
            let payload = background
                .spawn(async move { bridge.export_record(id, kind) })
                .await;
            let payload = match payload {
                Ok(payload) => payload,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| this.report_error(error.to_string(), cx));
                    return;
                }
            };
            let directory = std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let Ok(receiver) = cx
                .update(|_, cx| cx.prompt_for_new_path(&directory, Some(&payload.suggested_name)))
            else {
                return;
            };
            if let Ok(Ok(Some(path))) = receiver.await {
                let written = background
                    .spawn(async move { std::fs::write(&path, &payload.bytes) })
                    .await;
                if let Err(error) = written {
                    let _ = this.update(cx, |this, cx| this.report_error(error.to_string(), cx));
                }
            }
        })
        .detach();
    }

    /// "Export all (.zip)": cURL, request, response and SSE events of this record in one ZIP.
    fn export_bundle(&mut self, cx: &mut Context<Self>) {
        self.layout_open = false;
        self.export_open = false;
        self.return_focus = None;
        let Some(record) = self.display_record(cx) else {
            return;
        };
        if record.kind == "tunnel" || record.is_encrypted.unwrap_or(false) {
            return;
        }
        crate::workbench::common::export_bundle(vec![record.id.clone()], cx);
        cx.notify();
    }

    fn toggle_layout_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.layout_open {
            self.close_menus(true, window, cx);
        } else {
            self.open_menu(true, window, cx);
        }
    }

    fn toggle_export_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.export_open {
            self.close_menus(true, window, cx);
        } else {
            self.open_menu(false, window, cx);
        }
    }

    fn open_menu(&mut self, layout: bool, window: &mut Window, cx: &mut Context<Self>) {
        let current = window.focused(cx);
        if current.as_ref().is_none_or(|h| h != &self.menu_focus) {
            self.return_focus = current;
        }
        self.layout_open = layout;
        self.export_open = !layout;
        self.menu_focus.focus(window, cx);
        cx.notify();
    }

    fn close_menus(&mut self, restore_focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.layout_open || self.export_open;
        self.layout_open = false;
        self.export_open = false;
        let prev = self.return_focus.take();
        if restore_focus && let Some(handle) = prev {
            handle.focus(window, cx);
        }
        if changed {
            cx.notify();
        }
    }

    // --- rendering ------------------------------------------------------------------------

    fn render_header(
        &mut self,
        record: Option<&CaptureRecord>,
        window_width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let detached = self.is_detached();
        let (layout_position, hidden) = {
            let prefs = &self.store.read(cx).prefs;
            (prefs.inspector_position, prefs.inspector_hidden)
        };
        let selected = record.is_some();
        let tunnel = record.is_some_and(|r| r.kind == "tunnel");
        let exportable = record.is_some_and(|r| !r.is_encrypted.unwrap_or(false));
        let mut buttons: Vec<AnyElement> = Vec::new();
        if !detached {
            let current = if hidden { None } else { Some(layout_position) };
            let open = self.layout_open;
            let menu = open.then(|| {
                let items: [(&'static str, IconName, &'static str, bool, bool); 3] = [
                    (
                        "layout-right",
                        IconName::PanelRight,
                        "Right",
                        current == Some(InspectorPosition::Right),
                        true,
                    ),
                    (
                        "layout-below",
                        IconName::PanelBottom,
                        "Below",
                        current == Some(InspectorPosition::Below),
                        true,
                    ),
                    (
                        "layout-window",
                        IconName::ExternalLink,
                        "Open in window",
                        false,
                        selected,
                    ),
                ];
                deferred(
                    anchored().snap_to_window_with_margin(px(space::MD)).child(
                        div().mt(px(28.0)).child(ui_motion::fade_slide_down(
                            div()
                                .id("inspector-layout-menu")
                                .track_focus(&self.menu_focus)
                                .w(px(170.0))
                                .p(px(space::XS))
                                .flex()
                                .flex_col()
                                .rounded(px(radii::POPUP_MENU))
                                .border_1()
                                .border_color(palette.line.to_hsla())
                                .bg(palette.raised.to_hsla())
                                .shadow_md()
                                .on_key_down(cx.listener(
                                    |this, event: &KeyDownEvent, window, cx| {
                                        if event.keystroke.key == "escape"
                                            && !event.keystroke.modifiers.modified()
                                        {
                                            this.close_menus(true, window, cx);
                                            cx.stop_propagation();
                                            window.prevent_default();
                                        }
                                    },
                                ))
                                // Skip when the press lands on the trigger itself, otherwise the
                                // click that follows would immediately re-open the menu.
                                .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                                    if !this.header_hover.is_hovered("inspector-layout") {
                                        this.close_menus(false, window, cx);
                                    }
                                }))
                                .children(items.into_iter().map(
                                    |(id, icon, label, checked, enabled)| {
                                        let fg = if enabled { palette.text } else { palette.muted };
                                        div()
                                            .id(id)
                                            .flex()
                                            .items_center()
                                            .gap(px(space::MD))
                                            .px(px(space::MD))
                                            .py(px(space::SM))
                                            .rounded(px(radii::COLUMN_MENU_ITEM))
                                            .text_color(fg.to_hsla())
                                            .child(ui::icon(icon, 13.0, fg))
                                            .child(div().flex_1().child(label))
                                            .when(checked, |d| {
                                                d.child(ui::icon(
                                                    IconName::Check,
                                                    12.0,
                                                    palette.text,
                                                ))
                                            })
                                            .when(enabled, |d| {
                                                d.cursor_pointer()
                                                    .hover(|s| s.bg(palette.hover.to_hsla()))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.close_menus(true, window, cx);
                                                            // Re-choosing the active position would hide
                                                            // the inspector; a menu pick shouldn't.
                                                            if checked {
                                                                return;
                                                            }
                                                            match id {
                                                                "layout-right" => this
                                                                    .choose_position(
                                                                        InspectorPosition::Right,
                                                                        cx,
                                                                    ),
                                                                "layout-below" => this
                                                                    .choose_position(
                                                                        InspectorPosition::Below,
                                                                        cx,
                                                                    ),
                                                                _ => this.detach(cx),
                                                            }
                                                            cx.notify();
                                                        },
                                                    ))
                                            })
                                    },
                                )),
                            "inspector-layout-menu-in",
                            theme_motion::MENU_SLIDE_PX,
                            theme_motion::MENU_IN_MS,
                        )),
                    ),
                )
                .with_priority(1)
            });
            let (icon, tip) = match layout_position {
                InspectorPosition::Below => (IconName::PanelBottom, "Inspector layout: below"),
                InspectorPosition::Right => (IconName::PanelRight, "Inspector layout: right"),
            };
            let chevron = if glass::is_active(cx) {
                palette.text
            } else {
                palette.text_secondary
            };
            buttons.push(
                div()
                    .relative()
                    .child(
                        header_button(
                            "inspector-layout",
                            icon,
                            "Layout",
                            open,
                            false,
                            &self.header_hover,
                            &palette,
                            cx,
                        )
                        .child(ui::icon(IconName::ChevronDown, 10.0, chevron))
                        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_layout_menu(window, cx);
                        })),
                    )
                    .children(menu)
                    .into_any_element(),
            );
        }
        if !tunnel {
            let open = self.export_open;
            let menu = open.then(|| {
                // `None` is "Export all": every format in one ZIP.
                let items = [
                    (Some(ExportKind::Curl), "Export cURL"),
                    (Some(ExportKind::Request), "Export request"),
                    (Some(ExportKind::Response), "Export response"),
                    (Some(ExportKind::SseEvents), "Export SSE stream"),
                    (None, "Export all (.zip)"),
                ];
                deferred(
                    anchored().snap_to_window_with_margin(px(space::MD)).child(
                        div().mt(px(28.0)).child(ui_motion::fade_slide_down(
                            div()
                                .id("inspector-export-menu")
                                .track_focus(&self.menu_focus)
                                .w(px(170.0))
                                .p(px(space::XS))
                                .flex()
                                .flex_col()
                                .rounded(px(radii::POPUP_MENU))
                                .border_1()
                                .border_color(palette.line.to_hsla())
                                .bg(palette.raised.to_hsla())
                                .shadow_md()
                                .on_key_down(cx.listener(
                                    |this, event: &KeyDownEvent, window, cx| {
                                        if event.keystroke.key == "escape"
                                            && !event.keystroke.modifiers.modified()
                                        {
                                            this.close_menus(true, window, cx);
                                            cx.stop_propagation();
                                            window.prevent_default();
                                        }
                                    },
                                ))
                                // Clicking elsewhere dismisses the menu (the Layout menu already did).
                                .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                                    if this.export_open
                                        && !this.header_hover.is_hovered("inspector-export")
                                    {
                                        this.close_menus(false, window, cx);
                                    }
                                }))
                                .children(items.into_iter().map(|(kind, label)| {
                                    let enabled = exportable;
                                    div()
                                        .id(SharedString::from(format!("export-{label}")))
                                        .px(px(space::MD))
                                        .py(px(space::SM))
                                        .rounded(px(radii::COLUMN_MENU_ITEM))
                                        .text_color(if enabled {
                                            palette.text.to_hsla()
                                        } else {
                                            palette.muted.to_hsla()
                                        })
                                        .when(enabled, |d| {
                                            d.cursor_pointer()
                                                .hover(|s| s.bg(palette.hover.to_hsla()))
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.close_menus(true, window, cx);
                                                        match kind {
                                                            Some(kind) => {
                                                                this.export(kind, window, cx)
                                                            }
                                                            None => this.export_bundle(cx),
                                                        }
                                                    },
                                                ))
                                        })
                                        .when(!enabled, |d| {
                                            d.tooltip(|window, cx| {
                                                Tooltip::new(
                                                    "Only decrypted requests can be exported",
                                                )
                                                .build(window, cx)
                                            })
                                        })
                                        .child(label)
                                })),
                            "inspector-export-menu-in",
                            theme_motion::MENU_SLIDE_PX,
                            theme_motion::MENU_IN_MS,
                        )),
                    ),
                )
                .with_priority(1)
            });
            buttons.push(
                div()
                    .relative()
                    .child(
                        header_button(
                            "inspector-export",
                            IconName::ArrowDownToLine,
                            "Export",
                            open,
                            false,
                            &self.header_hover,
                            &palette,
                            cx,
                        )
                        .tooltip(|window, cx| {
                            Tooltip::new("Export selected request").build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_export_menu(window, cx);
                        })),
                    )
                    .children(menu)
                    .into_any_element(),
            );
        }
        let two_row = record.is_some() && self.two_row_header();
        let left_slot: AnyElement = if detached {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(typography::WINDOW_HEADER_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Inspector")
                .into_any_element()
        } else if let Some(record) = record {
            if two_row {
                self.render_summary_pills(record, cx)
            } else {
                self.render_one_line_summary_items(record, cx)
            }
        } else {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(palette.text_secondary.to_hsla())
                .font_weight(FontWeight::SEMIBOLD)
                .child("Inspector")
                .into_any_element()
        };
        let header = if detached {
            window_header_frame(
                "detached-inspector-header",
                metrics::WINDOW_HEADER_HEIGHT,
                &palette,
            )
            .min_w_0()
            .overflow_hidden()
            .justify_between()
            .gap(px(space::MD))
            .pr(px(space::MD))
        } else {
            div()
                .id("inspector-pane-header")
                // Same height as the filter bar so the two header rows line up across the split
                // and the glass button group gets 6px above and below.
                .h(px(PANE_HEADER_HEIGHT))
                .min_w_0()
                .overflow_hidden()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(space::MD))
                .pl(px(space::LG))
                .pr(px(crate::workbench::toolbar::ToolbarLayout::for_width(
                    window_width,
                )
                .trailing_inset()))
                .bg(palette.raised.opacity(0.35).to_hsla())
                .border_b_1()
                .border_color(palette.line.to_hsla())
        };
        let header = header.child(left_slot).child(glass_capsule(
            "insp-cap-actions",
            GlassSpec::chrome_pill("insp", Color::TRANSPARENT, None),
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(space::XXS))
                .p(px(space::XXS))
                .rounded_full()
                .children(buttons),
        ));
        match record.filter(|_| two_row) {
            // Narrow pane: badges and actions on the 44px row, the URL on its own strip below.
            Some(record) => div()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .min_w_0()
                .child(header.border_b_0())
                .child(self.render_url_strip(record, cx))
                .into_any_element(),
            None => header.into_any_element(),
        }
    }

    /// Below this docked pane width the header splits into two rows so the URL gets a full line.
    fn two_row_header(&self) -> bool {
        !self.is_detached() && self.panel_width.is_some_and(|w| w < TWO_ROW_HEADER_BELOW)
    }

    /// Height of the docked header, including the URL strip in two-row mode.
    fn header_height(&self) -> f32 {
        if self.record_id.is_some() && self.two_row_header() {
            PANE_HEADER_HEIGHT + URL_STRIP_HEIGHT
        } else {
            PANE_HEADER_HEIGHT
        }
    }

    /// Method and status badges only (two-row header, first row).
    fn render_summary_pills(&self, record: &CaptureRecord, cx: &mut Context<Self>) -> AnyElement {
        let (method_pill, status_pill) = self.summary_pills(record, cx);
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .overflow_hidden()
            .child(method_pill)
            .child(status_pill)
            .into_any_element()
    }

    /// The URL on its own line, shortened from the middle when it can't fit, with a copy button.
    fn render_url_strip(&self, record: &CaptureRecord, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let font_size = typography::CODE - 0.5;
        let width = self.panel_width.unwrap_or(TWO_ROW_HEADER_BELOW);
        // Mono advance is ~0.6em; reserve padding (2 × LG), gap and the copy button.
        let max_chars = ((width - 2.0 * space::LG - space::MD - 22.0) / (font_size * 0.6))
            .floor()
            .max(8.0) as usize;
        let full_url = record.url.clone();
        let shown = shorten_url_middle(&full_url, max_chars);
        let (copy_url, tooltip_url) = (full_url.clone(), full_url.clone());
        let text: AnyElement = if shown == full_url {
            ui::selectable_mono("insp-strip-url-text", full_url, cx)
                .whitespace_nowrap()
                .text_size(px(font_size))
                .text_color(palette.text.to_hsla())
                .into_any_element()
        } else {
            div()
                .font_family(ui::mono_font(cx))
                .whitespace_nowrap()
                .text_size(px(font_size))
                .text_color(palette.text.to_hsla())
                .child(SharedString::from(shown))
                .into_any_element()
        };
        div()
            .id("insp-url-strip")
            .h(px(URL_STRIP_HEIGHT))
            .flex_shrink_0()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(space::MD))
            .px(px(space::LG))
            .bg(palette.raised.opacity(0.35).to_hsla())
            .border_t_1()
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .child(
                div()
                    .id("insp-strip-url")
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .tooltip(move |window, cx| Tooltip::new(tooltip_url.clone()).build(window, cx))
                    .child(text),
            )
            .child(focusable_button(
                div()
                    .id("insp-strip-copy-url")
                    .size(px(22.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radii::COLUMN_MENU_ITEM))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .child(ui::icon(IconName::Copy, 12.0, palette.text_secondary))
                    .tooltip(|window, cx| Tooltip::new("Copy URL").build(window, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                        this.toast("Copied URL".into(), cx);
                    })),
                &palette,
            ))
            .into_any_element()
    }

    /// Single-line Proxyman-style `[METHOD] [200 OK] https://...` summary cluster.
    fn render_one_line_summary_items(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let (method_pill, status_pill) = self.summary_pills(record, cx);
        self.one_line_summary(record, method_pill, status_pill, &palette, cx)
    }

    /// The `[METHOD]` and `[200 OK]` badges.
    fn summary_pills(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> (Stateful<Div>, Stateful<Div>) {
        let palette = ActiveStreamglassTheme::palette(cx);
        let tunnel = record.kind == "tunnel";
        let status_label = if tunnel {
            if record.state == "interrupted" {
                "Interrupted".to_string()
            } else {
                "Encrypted".to_string()
            }
        } else {
            record
                .status_code
                .map(ui::format_status_with_reason)
                .or_else(|| (!record.state.is_empty()).then(|| record.state.clone()))
                .unwrap_or_else(|| "Pending".into())
        };
        let method_color = palette.method_color(&record.method);
        let status_color = summary_status_color(record, &palette);
        let method_pill = div()
            .id("insp-summary-method")
            .h(px(20.0))
            .px(px(space::MD))
            .flex()
            .items_center()
            .flex_shrink_0()
            .rounded(px(radii::BADGE))
            .border_1()
            .border_color(method_color.opacity(0.50).to_hsla())
            .bg(method_color.opacity(0.16).to_hsla())
            .text_size(px(10.5))
            .font_weight(FontWeight::BOLD)
            .text_color(method_color.to_hsla())
            .child(SharedString::from(record.method.clone()));
        let status_pill = div()
            .id("insp-summary-status")
            .h(px(20.0))
            .px(px(space::MD))
            .flex()
            .items_center()
            .gap(px(space::XS))
            .flex_shrink_0()
            .rounded(px(radii::BADGE))
            .border_1()
            .border_color(status_color.opacity(0.55).to_hsla())
            .bg(status_color.opacity(0.20).to_hsla())
            .text_size(px(10.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(status_color.to_hsla())
            .when(tunnel, |d| {
                d.child(ui::icon(IconName::LockKeyhole, 10.5, status_color))
            })
            .child(SharedString::from(status_label));
        (method_pill, status_pill)
    }

    fn one_line_summary(
        &self,
        record: &CaptureRecord,
        method_pill: Stateful<Div>,
        status_pill: Stateful<Div>,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let full_url = record.url.clone();
        let copy_url = full_url.clone();
        let tooltip_url = full_url.clone();
        let url_line = div()
            .id("insp-summary-url")
            .flex_1()
            .min_w_0()
            .overflow_x_scroll()
            .whitespace_nowrap()
            .tooltip(move |window, cx| Tooltip::new(tooltip_url.clone()).build(window, cx))
            .child(
                ui::selectable_mono("insp-summary-url-text", full_url, cx)
                    .whitespace_nowrap()
                    .text_size(px(typography::CODE - 0.5))
                    .text_color(palette.text.to_hsla()),
            );
        let copy_btn = glass_capsule(
            "insp-copy-url",
            GlassSpec::chrome_pill("insp", Color::TRANSPARENT, None),
            header_button(
                "insp-summary-copy-url",
                IconName::Copy,
                "Copy URL",
                false,
                false,
                &self.header_hover,
                palette,
                cx,
            )
            .tooltip(|window, cx| Tooltip::new("Copy URL").build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_url.clone()));
                this.toast("Copied URL".into(), cx);
            })),
        );
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .overflow_hidden()
            .child(method_pill)
            .child(status_pill)
            .child(url_line)
            .child(copy_btn)
            .into_any_element()
    }

    /// Optional capture-warning strip (and detached window one-line summary strip).
    fn render_summary_strips(
        &self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut strips: Vec<AnyElement> = Vec::new();
        if self.is_detached() {
            strips.push(
                div()
                    .h(px(32.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .px(px(space::LG))
                    .bg(palette.raised.opacity(0.35).to_hsla())
                    .border_b_1()
                    .border_color(palette.line.to_hsla())
                    .child(self.render_one_line_summary_items(record, cx))
                    .into_any_element(),
            );
        }
        if let Some(warning) = record.capture_warning.as_ref() {
            let suffix = if record.events.is_empty() {
                String::new()
            } else {
                format!(
                    " Showing {} of {} events.",
                    record.events.len(),
                    record.event_count
                )
            };
            strips.push(
                div()
                    .flex_shrink_0()
                    .px(px(space::LG))
                    .py(px(space::XS))
                    .bg(palette.q_warn.opacity(0.10).to_hsla())
                    .border_b_1()
                    .border_color(palette.line.to_hsla())
                    .child(
                        ui::selectable_muted(
                            "insp-summary-warning",
                            format!("{warning}{suffix}"),
                            &palette,
                        )
                        .text_size(px(typography::BANNER)),
                    )
                    .into_any_element(),
            );
        }
        strips
    }

    /// Render a Proxyman-style pane header bar: pinned bold `Request` / `Response` title +
    /// horizontally scrollable inline parameter tabs (trackpad swipe or mouse wheel) + optional
    /// right-edge trailing badge.
    fn render_pane_header_bar(
        &self,
        title: &'static str,
        tabs_scroll_id: &'static str,
        tabs_scroll: ScrollHandle,
        tabs: Vec<PaneTabSpec>,
        trailing: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let accent = palette.accent.to_hsla();
        let text_color = palette.text.to_hsla();
        let muted = palette.muted.to_hsla();
        let hover_bg = palette.hover.to_hsla();
        let count_fill = palette.line_subtle.to_hsla();
        let wheel_scroll = tabs_scroll.clone();
        let horizontal_wheel_overlay = canvas(
            |_, _, _| {},
            move |bounds, _, window, _| {
                let scroll = wheel_scroll.clone();
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                        return;
                    }
                    let delta = event.delta.pixel_delta(window.line_height());
                    let dx = f32::from(delta.x);
                    let dy = f32::from(delta.y);
                    // Translate vertical wheel scrolling over the tab strip into horizontal pan;
                    // horizontal trackpad swipes are already handled natively by overflow_x_scroll.
                    if dy.abs() <= dx.abs() || dy.abs() <= f32::EPSILON {
                        return;
                    }
                    let max_x = f32::from(scroll.max_offset().x).max(0.0);
                    if max_x <= 0.0 {
                        return;
                    }
                    let cur = scroll.offset();
                    let next_x = (f32::from(cur.x) + dy).clamp(-max_x, 0.0);
                    if (next_x - f32::from(cur.x)).abs() > 0.01 {
                        scroll.set_offset(point(gpui_kit::px(next_x), cur.y));
                        window.refresh();
                        cx.stop_propagation();
                    }
                });
            },
        )
        .absolute()
        .size_full();
        let tab_nav: Vec<(FocusHandle, PaneTabAction)> = tabs
            .iter()
            .map(|spec| (spec.focus.clone(), Rc::clone(&spec.on_select)))
            .collect();
        let key_scroll = tabs_scroll.clone();
        div()
            .h(px(PANE_TAB_BAR_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(space::MD))
            .px(px(space::LG))
            .bg(palette.raised.opacity(0.45).to_hsla())
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex_shrink_0()
                            .pr(px(space::SM))
                            .text_size(px(typography::BASE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(text_color)
                            .child(title),
                    )
                    .child(
                        div()
                            .w(px(1.0))
                            .h(px(13.0))
                            .flex_shrink_0()
                            .mr(px(space::XXS))
                            .bg(palette.line.to_hsla()),
                    )
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .child(horizontal_wheel_overlay)
                            .child(
                                div()
                                    .id(tabs_scroll_id)
                                    .w_full()
                                    .min_w_0()
                                    .h_full()
                                    .overflow_x_scroll()
                                    .track_scroll(&tabs_scroll)
                                    .flex()
                                    .items_center()
                                    .gap(px(space::XS))
                                    .on_key_down(cx.listener(
                                        move |this, event: &KeyDownEvent, window, cx| {
                                            if event.keystroke.modifiers.modified() {
                                                return;
                                            }
                                            let Some(current_ix) = tab_nav
                                                .iter()
                                                .position(|(h, _)| h.is_focused(window))
                                            else {
                                                return;
                                            };
                                            let len = tab_nav.len();
                                            let next_ix = match event.keystroke.key.as_str() {
                                                "left" => (current_ix + len - 1) % len,
                                                "right" => (current_ix + 1) % len,
                                                "home" => 0,
                                                "end" => len - 1,
                                                _ => return,
                                            };
                                            let (next_focus, select) = &tab_nav[next_ix];
                                            next_focus.focus(window, cx);
                                            key_scroll.scroll_to_item(next_ix);
                                            select(this, window, cx);
                                            cx.stop_propagation();
                                            window.prevent_default();
                                        },
                                    ))
                                    .children(tabs.into_iter().map(move |spec| {
                                        let PaneTabSpec {
                                            id,
                                            label,
                                            count,
                                            active,
                                            focus,
                                            on_select,
                                        } = spec;
                                        let focus = focus.tab_stop(active);
                                        let palette_copy = palette;
                                        div()
                                            .id(id)
                                            .track_focus(&focus)
                                            .on_any_mouse_down(|_, window, _| {
                                                window.prevent_default()
                                            })
                                            .focus_visible(move |s| {
                                                s.shadow(focus_ring_inset_shadow(&palette_copy))
                                            })
                                            .h_full()
                                            .px(px(space::SM))
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(space::XS))
                                            .cursor_pointer()
                                            .border_b_2()
                                            .border_color(if active {
                                                accent
                                            } else {
                                                gpui_kit::hsla(0.0, 0.0, 0.0, 0.0)
                                            })
                                            .text_size(px(typography::INSPECTOR_TAB))
                                            .font_weight(if active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(if active { accent } else { muted })
                                            .when(!active, |d| {
                                                d.hover(move |s| {
                                                    s.text_color(text_color).bg(hover_bg)
                                                })
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                on_select(this, window, cx);
                                            }))
                                            .child(label)
                                            .when_some(count.filter(|c| *c > 0), |d, c| {
                                                // Count chip: a faint capsule so the number reads as
                                                // metadata, not part of the label.
                                                d.child(
                                                    div()
                                                        .min_w(px(16.0))
                                                        .h(px(14.0))
                                                        .px(px(space::XS))
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .rounded(px(radii::PILL))
                                                        .bg(count_fill)
                                                        .text_size(px(typography::INSPECTOR_PILL))
                                                        .text_color(if active {
                                                            accent
                                                        } else {
                                                            muted
                                                        })
                                                        .child(c.to_string()),
                                                )
                                            })
                                    })),
                            ),
                    ),
            )
            .children(trailing)
            .into_any_element()
    }

    fn render_paused(&self, gate: &PendingGate, cx: &mut Context<Self>) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let token = gate.token.clone();
        ui::card(&palette)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(space::SM))
                    .child(ui::icon(IconName::Pause, 14.0, palette.q_warn))
                    .child(
                        ui::selectable_text(
                            "insp-paused-title",
                            format!("Paused at {}", gate.stage),
                        )
                        .font_weight(FontWeight::SEMIBOLD),
                    ),
            )
            .child(ui::selectable_muted(
                "insp-paused-desc",
                "Paused. Edit it in Breakpoints.",
                &palette,
            ))
            .child(
                div().child(
                    Button::new("open-breakpoint-editor")
                        .label("Open breakpoint editor")
                        .icon(IconName::ExternalLink)
                        .with_variant(ButtonVariant::Primary)
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            crate::request_route(
                                UtilityWindowRoute::Paused {
                                    token: Some(token.clone()),
                                    automatic: false,
                                },
                                cx,
                            );
                        })),
                ),
            )
            .into_any_element()
    }

    fn render_content(
        &mut self,
        record: &CaptureRecord,
        tab: InspectorTab,
        include_banners: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut children: Vec<AnyElement> = Vec::new();
        if include_banners && let Some(error) = &self.load_error {
            children.push(
                ui::selectable_error_text("insp-load-error", error.clone(), &palette)
                    .into_any_element(),
            );
        }
        if record.kind == "tunnel" {
            children.push(self.render_tunnel(record, cx));
        } else {
            if include_banners && let Some(gate) = self.pending_gate(cx) {
                children.push(self.render_paused(&gate, cx));
            }
            children.push(match tab {
                InspectorTab::Overview => self.render_overview(record, cx),
                InspectorTab::Request => self.render_request(record, cx),
                InspectorTab::Response => self.render_response(record, window, cx),
                InspectorTab::Events => self.render_events(record, false, window, cx),
                InspectorTab::Console => self.render_console(record, cx),
            });
        }
        let index = Self::tab_index(tab);
        div()
            .id(SharedString::from(format!("inspector-content-{index}")))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .restrict_scroll_to_axis()
            .track_scroll(&self.scroll[index])
            .pt(px(space::LG))
            .px(px(space::LG))
            .pb(px(space::XL))
            .child(ui_motion::fade_slide_up(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(space::MD))
                    .children(children),
                ElementId::NamedInteger(
                    SharedString::from(format!("inspector-tab-anim-{index}")),
                    self.tab_epoch,
                ),
                6.0,
                theme_motion::DETAILS_MS,
            ))
            .into_any_element()
    }

    fn render_request_pane(
        &mut self,
        record: &CaptureRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let req_headers_count = record.request.as_ref().map_or(0, |r| r.headers.len());
        let (query_count, cookies_count) = self
            .cached_request_structure(record)
            .map(|s| (s.query.len(), s.cookies.len()))
            .unwrap_or_else(|| (http_structure::parse_query(&record.url).len(), 0));
        let active = self.request_tab;
        let tabs = RequestPaneTab::ALL
            .into_iter()
            .enumerate()
            .map(|(ix, tab)| {
                let count = match tab {
                    RequestPaneTab::Headers => Some(req_headers_count),
                    RequestPaneTab::Query => Some(query_count),
                    RequestPaneTab::Cookies => Some(cookies_count),
                    RequestPaneTab::Overview | RequestPaneTab::Body | RequestPaneTab::Raw => None,
                };
                PaneTabSpec {
                    id: SharedString::from(format!("insp-req-tab-{}", tab.label())),
                    label: tab.label(),
                    count,
                    active: tab == active,
                    focus: self.request_tab_focus[ix].clone(),
                    on_select: Rc::new(
                        move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                            this.select_request_tab(tab, window, cx);
                        },
                    ),
                }
            })
            .collect();
        let header = self.render_pane_header_bar(
            "Request",
            "insp-req-tabs-scroll",
            self.request_tabs_scroll.clone(),
            tabs,
            None,
            cx,
        );

        let is_full_bleed = match active {
            RequestPaneTab::Headers | RequestPaneTab::Query | RequestPaneTab::Cookies => true,
            RequestPaneTab::Body => {
                let has_form_or_mp = self
                    .cached_request_structure(record)
                    .is_some_and(|s| !s.form.is_empty() || !s.parts.is_empty());
                !has_form_or_mp
            }
            _ => false,
        };
        let scroll_idx = match active {
            RequestPaneTab::Overview => Self::tab_index(InspectorTab::Overview),
            _ => Self::tab_index(InspectorTab::Request),
        };
        let pane_scroll = self.scroll[scroll_idx].clone();
        let inner: AnyElement = match active {
            RequestPaneTab::Overview => div()
                .p(px(space::LG))
                .pb(px(space::XL))
                .child(self.render_overview(record, cx))
                .into_any_element(),
            RequestPaneTab::Headers => self.render_request_headers(record, &pane_scroll, cx),
            RequestPaneTab::Query => self.render_request_query(record, &pane_scroll, cx),
            RequestPaneTab::Body => self.render_request_body(record, cx),
            RequestPaneTab::Cookies => self.render_request_cookies(record, &pane_scroll, cx),
            RequestPaneTab::Raw => self.render_request_raw(record, cx),
        };
        let content: AnyElement = if is_full_bleed {
            div()
                .id("inspector-req-pane-body")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .child(inner)
                .into_any_element()
        } else {
            div()
                .id("inspector-req-pane-scroll")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .restrict_scroll_to_axis()
                .track_scroll(&self.scroll[scroll_idx])
                .child(inner)
                .into_any_element()
        };
        div()
            .min_w_0()
            .min_h_0()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(content)
            .into_any_element()
    }

    fn render_response_pane(
        &mut self,
        record: &CaptureRecord,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let resp_headers_count = record.response.as_ref().map_or(0, |r| r.headers.len());
        let set_cookie_count = record.response.as_ref().map_or(0, |r| {
            http_structure::header_values(&r.headers, "set-cookie").len()
        });
        let events_count = record.events.len();
        let console_count = record.logs.as_ref().map_or(0, Vec::len);
        let active = self.response_tab;
        let tabs = ResponsePaneTab::ALL
            .into_iter()
            .enumerate()
            .map(|(ix, tab)| {
                let count = match tab {
                    ResponsePaneTab::Headers => Some(resp_headers_count),
                    ResponsePaneTab::SetCookie => Some(set_cookie_count),
                    ResponsePaneTab::Events => Some(events_count),
                    ResponsePaneTab::Console => Some(console_count),
                    ResponsePaneTab::Body | ResponsePaneTab::Raw => None,
                };
                PaneTabSpec {
                    id: SharedString::from(format!("insp-res-tab-{}", tab.label())),
                    label: tab.label(),
                    count,
                    active: tab == active,
                    focus: self.response_tab_focus[ix].clone(),
                    on_select: Rc::new(
                        move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                            this.select_response_tab(tab, window, cx);
                        },
                    ),
                }
            })
            .collect();
        let format_badge = response_format_badge(record).map(|fmt| {
            div()
                .flex_shrink_0()
                .px(px(space::SM))
                .py(px(space::XXS))
                .rounded(px(radii::BADGE))
                .border_1()
                .border_color(palette.line.to_hsla())
                .bg(palette.panel.to_hsla())
                .text_size(px(typography::INSPECTOR_PILL))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text_secondary.to_hsla())
                .child(fmt)
                .into_any_element()
        });
        let header = self.render_pane_header_bar(
            "Response",
            "insp-res-tabs-scroll",
            self.response_tabs_scroll.clone(),
            tabs,
            format_badge,
            cx,
        );

        let has_image = self.image.as_ref().is_some_and(|i| i.preview.is_some());
        let is_full_bleed = matches!(
            active,
            ResponsePaneTab::Headers | ResponsePaneTab::SetCookie | ResponsePaneTab::Events
        ) || (matches!(active, ResponsePaneTab::Body) && !has_image);
        let scroll_idx = match active {
            ResponsePaneTab::Events => Self::tab_index(InspectorTab::Events),
            ResponsePaneTab::Console => Self::tab_index(InspectorTab::Console),
            _ => Self::tab_index(InspectorTab::Response),
        };
        let pane_scroll = self.scroll[scroll_idx].clone();
        let inner: AnyElement = match active {
            ResponsePaneTab::Headers => self.render_response_headers(record, &pane_scroll, cx),
            ResponsePaneTab::Body => self.render_response_body(record, window, cx),
            ResponsePaneTab::SetCookie => self.render_response_set_cookie(record, &pane_scroll, cx),
            ResponsePaneTab::Raw => self.render_response_raw(record, cx),
            ResponsePaneTab::Events => self.render_events(record, true, window, cx),
            ResponsePaneTab::Console => div()
                .p(px(space::LG))
                .pb(px(space::XL))
                .child(self.render_console(record, cx))
                .into_any_element(),
        };
        let content: AnyElement = if is_full_bleed {
            div()
                .id("inspector-res-pane-body")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .child(inner)
                .into_any_element()
        } else {
            div()
                .id("inspector-res-pane-scroll")
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .restrict_scroll_to_axis()
                .track_scroll(&self.scroll[scroll_idx])
                .child(inner)
                .into_any_element()
        };
        div()
            .min_w_0()
            .min_h_0()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(content)
            .into_any_element()
    }

    /// Proxyman-style two-pane inspector:
    /// - Horizontal 50:50 split (Left = Request, Right = Response) when docked Below or Detached.
    /// - Vertical 50:50 split (Top = Request, Bottom = Response) when docked on the Right.
    fn render_proxyman_split(
        &mut self,
        record: &CaptureRecord,
        horizontal: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mut out: Vec<AnyElement> = Vec::new();

        // Render load error or paused banner once above the split so it isn't duplicated.
        let mut banners: Vec<AnyElement> = Vec::new();
        if let Some(error) = &self.load_error {
            banners.push(
                ui::selectable_error_text("insp-load-error", error.clone(), &palette)
                    .into_any_element(),
            );
        }
        if let Some(gate) = self.pending_gate(cx) {
            banners.push(self.render_paused(&gate, cx));
        }
        if !banners.is_empty() {
            out.push(
                div()
                    .flex_none()
                    .px(px(space::LG))
                    .py(px(space::SM))
                    .border_b_1()
                    .border_color(palette.line.to_hsla())
                    .flex()
                    .flex_col()
                    .gap(px(space::SM))
                    .children(banners)
                    .into_any_element(),
            );
        }

        let req_pane_inner = self.render_request_pane(record, cx);
        let res_pane_inner = self.render_response_pane(record, window, cx);
        let accent = palette.accent.to_hsla();

        if horizontal {
            let mut left_pane = div()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .child(req_pane_inner);
            if let Some(total_w) = self.panel_width.filter(|w| *w > BELOW_SPLIT_HANDLE_PX) {
                left_pane = left_pane
                    .flex_none()
                    .w(px(below_left_width_px(self.below_split_ratio, total_w)));
            } else {
                left_pane = left_pane.flex_1();
            }
            let line_color = if self.below_split_dragging {
                accent
            } else {
                palette.line.to_hsla()
            };
            let splitter = div()
                .id("inspector-below-splitter")
                .w(px(BELOW_SPLIT_HANDLE_PX))
                .flex_none()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_col_resize()
                .group("below-splitter")
                .on_drag(BelowSplitDrag, |_, _, _, cx| cx.new(|_| BelowSplitGhost))
                .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        this.below_split_ratio = BELOW_SPLIT_DEFAULT;
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .w(px(1.0))
                        .h_full()
                        .bg(line_color)
                        .group_hover("below-splitter", move |s| s.w(px(2.0)).bg(accent)),
                );
            let right_pane = div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .child(res_pane_inner);
            out.push(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .flex()
                    .on_drag_move(cx.listener(Self::on_below_split_move))
                    .on_drop(cx.listener(|this, _: &BelowSplitDrag, _, cx| {
                        this.below_split_dragging = false;
                        cx.notify();
                    }))
                    .child(left_pane)
                    .child(splitter)
                    .child(right_pane)
                    .into_any_element(),
            );
        } else {
            let header_h = self.header_height();
            let mut top_pane = div()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(req_pane_inner);
            if let Some(total_h) = self
                .panel_height
                .map(|h| (h - header_h).max(0.0))
                .filter(|h| *h > BELOW_SPLIT_HANDLE_PX)
            {
                top_pane = top_pane
                    .flex_none()
                    .h(px(right_top_height_px(self.right_split_ratio, total_h)));
            } else {
                top_pane = top_pane.flex_1();
            }
            let line_color = if self.right_split_dragging {
                accent
            } else {
                palette.line.to_hsla()
            };
            let splitter = div()
                .id("inspector-right-splitter")
                .h(px(BELOW_SPLIT_HANDLE_PX))
                .flex_none()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_row_resize()
                .group("right-splitter")
                .on_drag(RightSplitDrag, |_, _, _, cx| cx.new(|_| BelowSplitGhost))
                .on_click(cx.listener(|this, event: &ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        this.right_split_ratio = BELOW_SPLIT_DEFAULT;
                        cx.notify();
                    }
                }))
                .child(
                    div()
                        .h(px(1.0))
                        .w_full()
                        .bg(line_color)
                        .group_hover("right-splitter", move |s| s.h(px(2.0)).bg(accent)),
                );
            let bottom_pane = div()
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .child(res_pane_inner);
            out.push(
                div()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .size_full()
                    .flex()
                    .flex_col()
                    .on_drag_move(cx.listener(Self::on_right_split_move))
                    .on_drop(cx.listener(|this, _: &RightSplitDrag, _, cx| {
                        this.right_split_dragging = false;
                        cx.notify();
                    }))
                    .child(top_pane)
                    .child(splitter)
                    .child(bottom_pane)
                    .into_any_element(),
            );
        }
        out
    }

    /// Run a TLS allowlist change off the UI thread through the engine, then toast.
    fn update_tls_domains(
        &mut self,
        change: impl FnOnce(Vec<String>) -> Vec<String> + Send + 'static,
        success: String,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        cx.notify();
        let bridge = crate::bridge(cx);
        let task = cx.background_executor().spawn(async move {
            let current = bridge.snapshot()?.settings.settings.tls_domains.clone();
            let update = SettingsUpdate {
                tls_domains: Some(change(current)),
                ..Default::default()
            };
            bridge.settings_update(update)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(settings) => {
                        this.store.update(cx, |store, cx| {
                            store.snapshot.settings = std::sync::Arc::new(settings);
                            store.action_error = None;
                            cx.emit(StoreEvent::MenuStateChanged);
                            cx.notify();
                        });
                        this.toast(success, cx);
                    }
                    Err(error) => this.report_error(error.to_string(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// "Enable SSL inspection…": add the host to the TLS allowlist.
    pub(super) fn enable_inspection(&mut self, host: String, cx: &mut Context<Self>) {
        let message = format!(
            "SSL inspection enabled for {host}. \
             New requests will be inspected when the client reconnects."
        );
        self.update_tls_domains(
            move |mut domains| {
                if !domains.contains(&host) {
                    domains.push(host);
                }
                domains
            },
            message,
            cx,
        );
    }

    /// "Stop inspecting <host>": remove every allowlist entry covering the host.
    pub(super) fn remove_from_allowlist(&mut self, host: String, cx: &mut Context<Self>) {
        let message = format!(
            "Removed {host} from the TLS allowlist. \
             New connections pass through without inspection."
        );
        self.update_tls_domains(
            move |domains| {
                domains
                    .into_iter()
                    .filter(|d| !overview::domain_covers(d, &host, true))
                    .collect()
            },
            message,
            cx,
        );
    }

    pub(super) fn open_tls_settings(&mut self, cx: &mut Context<Self>) {
        crate::request_route(
            UtilityWindowRoute::Settings {
                section: Some(SettingsSection::Tls),
            },
            cx,
        );
    }

    pub(super) fn open_device_setup(&mut self, cx: &mut Context<Self>) {
        crate::request_route(
            UtilityWindowRoute::ConnectDevice {
                page: None::<SetupPage>,
            },
            cx,
        );
    }
}

/// Header icon button whose label expands on hover (`IconButton` + animated `.tool-label`).
/// Height of the docked inspector header; matches the filter bar (44px).
const PANE_HEADER_HEIGHT: f32 = 44.0;
/// URL strip under the header in two-row mode.
const URL_STRIP_HEIGHT: f32 = 30.0;
/// Height of the Request / Response pane tab bars.
const PANE_TAB_BAR_HEIGHT: f32 = 30.0;
/// Docked inspector width below which the header uses two rows.
const TWO_ROW_HEADER_BELOW: f32 = 520.0;

/// Shortens `url` to at most `max_chars` characters: first drop the scheme, then keep the host
/// and as many trailing path segments as fit (`host/…/a/b`), and finally cut characters from the
/// middle. Returns `url` unchanged when it already fits.
fn shorten_url_middle(url: &str, max_chars: usize) -> String {
    let len = |s: &str| s.chars().count();
    if len(url) <= max_chars {
        return url.to_string();
    }
    let bare = url.split_once("://").map_or(url, |(_, rest)| rest);
    if len(bare) <= max_chars {
        return bare.to_string();
    }
    if let Some((host, path)) = bare.split_once('/') {
        let segments: Vec<&str> = path.split('/').collect();
        for keep in (1..segments.len()).rev() {
            let tail = segments[segments.len() - keep..].join("/");
            let candidate = format!("{host}/…/{tail}");
            if len(&candidate) <= max_chars {
                return candidate;
            }
        }
    }
    let chars: Vec<char> = bare.chars().collect();
    let keep = max_chars.saturating_sub(1);
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let mut out: String = chars[..head].iter().collect();
    out.push('…');
    out.extend(&chars[chars.len() - tail..]);
    out
}

#[allow(clippy::too_many_arguments)]
fn header_button(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    active: bool,
    disabled: bool,
    hover: &HoverExpandTracker,
    palette: &StreamglassPalette,
    cx: &mut Context<InspectorPanel>,
) -> Stateful<Div> {
    let glass_active = glass::is_active(cx);
    // On glass, idle icons use the primary text colour (see the toolbar's `tool_button`).
    let color = if disabled {
        palette.muted.opacity(0.5)
    } else if active || glass_active {
        palette.text
    } else {
        palette.text_secondary
    };
    let hovered = hover.is_hovered(id) && !disabled;
    let dark = ActiveStreamglassTheme::mode(cx).is_dark();
    let button = if glass_active {
        expand_icon_button_glass(id, icon, color, active, hovered, disabled, dark, palette)
    } else {
        expand_icon_button(id, icon, color, active, hovered, disabled, palette)
    };
    button
        .text_size(px(11.0))
        .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
            let want = *hovered && !disabled;
            crate::components::apply_hover(
                this,
                cx,
                |view: &mut InspectorPanel| &mut view.header_hover,
                id,
                want,
                Some(window.mouse_position()),
            );
        }))
        .children(
            (!disabled)
                .then(|| hover.render_label(id, label, 5.0, 11.0, FontWeight::MEDIUM))
                .flatten(),
        )
}

/// Keyboard-key chip for the empty-state hints.
fn key_chip(label: &'static str, palette: &StreamglassPalette) -> Div {
    div()
        .min_w(px(20.0))
        .h(px(20.0))
        .px(px(space::SM))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(radii::BADGE))
        .border_1()
        .border_color(palette.line_strong.to_hsla())
        .bg(palette.raised.to_hsla())
        .text_size(px(typography::INSPECTOR_PILL))
        .text_color(palette.text_secondary.to_hsla())
        .child(label)
}

/// Empty state shown while no request is selected: what the pane is for, plus the two shortcuts
/// that make it useful (move through the list, jump between tabs).
fn render_no_selection(palette: &StreamglassPalette) -> AnyElement {
    let hint = |keys: Vec<&'static str>, text: &'static str| {
        div()
            .flex()
            .items_center()
            .gap(px(space::SM))
            .children(keys.into_iter().map(|k| key_chip(k, palette)))
            .child(
                div()
                    .text_size(px(typography::BADGE))
                    .text_color(palette.muted.to_hsla())
                    .child(text),
            )
    };
    ui_motion::fade_in(
        div()
            .id("inspector-empty")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(space::LG))
            .px(px(space::XXL))
            .py(px(space::XXXL))
            .text_center()
            .child(
                div()
                    .size(px(44.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .border_1()
                    .border_color(palette.line.to_hsla())
                    .bg(palette.raised.opacity(0.6).to_hsla())
                    .child(ui::icon(IconName::Braces, 20.0, palette.muted)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(space::XS))
                    .child(
                        div()
                            .text_size(px(typography::H2))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla())
                            .child("No request selected"),
                    )
                    .child(
                        div()
                            .max_w(px(260.0))
                            .text_color(palette.muted.to_hsla())
                            .child("Select a request in the list to see its headers, body, timing and events."),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(space::SM))
                    .child(hint(vec!["↑", "↓"], "Move through requests"))
                    .child(hint(vec!["⌘", "1–5"], "Switch inspector tab")),
            ),
        "inspector-empty-in",
        theme_motion::CONTENT_SWAP_MS,
    )
    .into_any_element()
}

/// Minimal record from a table row, shown until the detail arrives.
#[must_use]
pub fn record_from_row(row: &StateRow) -> CaptureRecord {
    CaptureRecord {
        id: row.id.clone(),
        kind: row.kind.clone(),
        is_encrypted: row.is_encrypted,
        ssl_inspected: row.ssl_inspected,
        host: row.host.clone(),
        port: row.port,
        url: row.url.clone(),
        method: row.method.clone(),
        status_code: row.status_code,
        device: row.device.clone(),
        started_at: row.started_at,
        ended_at: row.ended_at,
        duration_ms: row.duration_ms,
        state: row.state.clone(),
        event_count: row.event_count,
        error: row.error.clone(),
        interruption_reason: row.interruption_reason.clone(),
        tls_failure: row.tls_failure.clone(),
        application: row.application.clone(),
        client_is_local: row.client_is_local,
        device_id: row.device_id.clone(),
        device_name: row.device_name.clone(),
        annotation: row.annotation.clone(),
        pinned: Some(row.pinned),
        is_sse: Some(row.is_sse),
        ..CaptureRecord::default()
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let entity = cx.entity();
        let record = self.display_record(cx);
        let window_width = crate::zoom::logical(window.viewport_size().width);
        let header = self.render_header(record.as_deref(), window_width, cx);
        let horizontal = self.is_horizontal_split(cx);
        let body: Vec<AnyElement> = match &record {
            Some(record) if record.kind != "tunnel" => {
                let mut out = self.render_summary_strips(record, cx);
                let split = self.render_proxyman_split(record, horizontal, window, cx);
                // Selecting another request cross-fades the panes in. It starts at 55% rather
                // than 0 so arrowing quickly through the list doesn't strobe the inspector.
                out.push(
                    div()
                        .flex_1()
                        .min_h_0()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .children(split)
                        .with_animation(
                            ElementId::NamedInteger(
                                SharedString::from("inspector-record-swap"),
                                self.record_epoch,
                            ),
                            Animation::new(Duration::from_millis(theme_motion::CONTENT_SWAP_MS))
                                .with_easing(ease_out_quint()),
                            |el, delta| el.opacity(0.55 + 0.45 * delta),
                        )
                        .into_any_element(),
                );
                out
            }
            Some(record) => {
                let mut out = self.render_summary_strips(record, cx);
                out.push(self.render_content(record, InspectorTab::Overview, true, window, cx));
                out
            }
            None => vec![render_no_selection(&palette)],
        };
        div()
            .key_context(INSPECTOR_CONTEXT)
            .relative()
            .size_full()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(palette.panel.to_hsla())
            .text_color(palette.text.to_hsla())
            .text_size(px(typography::BASE))
            .on_action(
                cx.listener(|this, _: &actions::InspectOverview, window, cx| {
                    this.select_tab(InspectorTab::Overview, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::InspectRequest, window, cx| {
                    this.select_tab(InspectorTab::Request, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::InspectResponse, window, cx| {
                    this.select_tab(InspectorTab::Response, window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &actions::InspectEvents, window, cx| {
                this.select_tab(InspectorTab::Events, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &actions::InspectConsole, window, cx| {
                    this.select_tab(InspectorTab::Console, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::InspectPrevTab, window, cx| {
                    this.cycle_tab(-1, window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &actions::InspectNextTab, window, cx| {
                    this.cycle_tab(1, window, cx)
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if (this.layout_open || this.export_open)
                    && event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.modified()
                {
                    this.close_menus(true, window, cx);
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let w = zoom::logical(bounds.size.width);
                        let h = zoom::logical(bounds.size.height);
                        let ox = zoom::logical(bounds.origin.x);
                        let oy = zoom::logical(bounds.origin.y);
                        entity.update(cx, |this, cx| {
                            let w_changed =
                                this.panel_width.is_none_or(|prev| (prev - w).abs() > 0.5);
                            let h_changed =
                                this.panel_height.is_none_or(|prev| (prev - h).abs() > 0.5);
                            let ox_changed = this
                                .panel_origin_x
                                .is_none_or(|prev| (prev - ox).abs() > 0.5);
                            let oy_changed = this
                                .panel_origin_y
                                .is_none_or(|prev| (prev - oy).abs() > 0.5);
                            if w_changed || h_changed || ox_changed || oy_changed {
                                this.panel_width = Some(w);
                                this.panel_height = Some(h);
                                this.panel_origin_x = Some(ox);
                                this.panel_origin_y = Some(oy);
                                cx.notify();
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(glass_scope_begin("insp"))
            .child(header)
            .children(body)
            .when(!self.is_detached(), |el| {
                el.child(walkthrough::walkthrough_target(
                    walkthrough::targets::INSPECTOR,
                ))
            })
            .child(glass_scope_sweep("insp"))
    }
}

// ---------------------------------------------------------------------------
// Detached window
// ---------------------------------------------------------------------------

/// Detached inspector window body (`?record=<id>`, 1100×940): the inspector locked to one
/// capture under an `h1 Inspector` window header; no toolbar, sidebar or footer.
pub struct DetachedInspectorWindow {
    capture_id: String,
    panel: Entity<InspectorPanel>,
    _activation: Subscription,
}

impl DetachedInspectorWindow {
    /// Creates a detached inspector window locked to `capture_id`.
    #[must_use]
    pub fn new(capture_id: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        crate::components::motion::track_window_activity(window, cx);
        let id = capture_id.clone();
        let panel = cx.new(|cx| InspectorPanel::locked(id, window, cx));
        let activation = cx.observe_window_activation(window, |_, window, cx| {
            if window.is_window_active() {
                crate::set_focused_menu_role(MenuWindowRole::Detached, cx);
            }
        });
        Self {
            capture_id,
            panel,
            _activation: activation,
        }
    }

    /// Returns the locked capture ID.
    #[must_use]
    pub fn capture_id(&self) -> &str {
        &self.capture_id
    }

    /// Returns the embedded inspector panel entity.
    #[must_use]
    pub fn panel(&self) -> &Entity<InspectorPanel> {
        &self.panel
    }
}

impl Render for DetachedInspectorWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        window_drag_root(
            div()
                .id("detached-inspector-window")
                .key_context(contexts::AUX_WINDOW)
                .size_full()
                .bg(palette.bg.to_hsla())
                .child(self.panel.clone()),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn shorten_url_middle_keeps_host_and_tail() {
        use super::shorten_url_middle as f;
        let url = "https://api.example.com/v2/bookings/8812/payments";
        assert_eq!(f(url, 80), url);
        assert_eq!(f(url, 42), "api.example.com/v2/bookings/8812/payments");
        assert_eq!(f(url, 34), "api.example.com/…/8812/payments");
        assert_eq!(f(url, 26), "api.example.com/…/payments");
        let cut = f(url, 12);
        assert_eq!(cut.chars().count(), 12);
        assert!(cut.starts_with("api.e") && cut.ends_with("ents") && cut.contains('…'));
    }

    use super::*;

    #[test]
    fn image_cache_key_tracks_record_side_and_body_changes() {
        let large_a = format!("{}M{}", "A".repeat(128), "Z".repeat(128));
        let large_a_clone = large_a.clone();
        let k1 = image_cache_key("rec-1", MessageSide::Response, &large_a, Some("image/png"));
        let k2 = image_cache_key(
            "rec-1",
            MessageSide::Response,
            &large_a_clone,
            Some("image/png"),
        );
        assert_eq!(k1, k2);

        let diff_record =
            image_cache_key("rec-2", MessageSide::Response, &large_a, Some("image/png"));
        assert_ne!(k1, diff_record);

        let diff_side = image_cache_key("rec-1", MessageSide::Request, &large_a, Some("image/png"));
        assert_ne!(k1, diff_side);

        let diff_len = image_cache_key(
            "rec-1",
            MessageSide::Response,
            &format!("{large_a}="),
            Some("image/png"),
        );
        assert_ne!(k1, diff_len);

        let diff_prefix = image_cache_key(
            "rec-1",
            MessageSide::Response,
            &format!("B{}M{}", "A".repeat(127), "Z".repeat(128)),
            Some("image/png"),
        );
        assert_ne!(k1, diff_prefix);

        let diff_suffix = image_cache_key(
            "rec-1",
            MessageSide::Response,
            &format!("{}M{}Y", "A".repeat(128), "Z".repeat(127)),
            Some("image/png"),
        );
        assert_ne!(k1, diff_suffix);

        let diff_ct = image_cache_key("rec-1", MessageSide::Response, &large_a, Some("image/jpeg"));
        assert_ne!(k1, diff_ct);
    }

    #[test]
    fn below_split_partitions_tabs_and_clamps_ratio() {
        assert_eq!(
            BELOW_LEFT_TABS,
            [InspectorTab::Overview, InspectorTab::Request]
        );
        assert_eq!(
            BELOW_RIGHT_TABS,
            [
                InspectorTab::Response,
                InspectorTab::Events,
                InspectorTab::Console,
            ]
        );
        assert!(is_below_left_tab(InspectorTab::Overview));
        assert!(is_below_left_tab(InspectorTab::Request));
        assert!(!is_below_left_tab(InspectorTab::Response));
        assert!(!is_below_left_tab(InspectorTab::Events));
        assert!(!is_below_left_tab(InspectorTab::Console));

        // 50:50 default on 1005px (1000px usable after 5px splitter) -> 500px left.
        assert_eq!(below_left_width_px(0.5, 1005.0), 500.0);
        // Extreme ratios respect the 220px minimum per side.
        assert_eq!(below_left_width_px(0.0, 1005.0), 220.0);
        assert_eq!(below_left_width_px(1.0, 1005.0), 780.0);
        // Vertical right-dock split respects 140px minimum per side.
        assert_eq!(right_top_height_px(0.5, 605.0), 300.0);
        assert_eq!(right_top_height_px(0.0, 605.0), 140.0);
        assert_eq!(right_top_height_px(1.0, 605.0), 460.0);
    }

    #[test]
    fn proxyman_pane_tabs_status_reason_and_raw_formatting() {
        assert_eq!(
            RequestPaneTab::ALL.map(RequestPaneTab::label),
            ["Overview", "Headers", "Query", "Body", "Cookies", "Raw"]
        );
        assert_eq!(
            ResponsePaneTab::ALL.map(ResponsePaneTab::label),
            ["Headers", "Body", "Set-Cookie", "Raw", "SSE", "Console"]
        );
        assert_eq!(RequestPaneTab::default(), RequestPaneTab::Body);
        assert_eq!(ResponsePaneTab::default(), ResponsePaneTab::Body);
        assert_eq!(ui::format_status_with_reason(200), "200 OK");
        assert_eq!(ui::format_status_with_reason(404), "404 Not Found");
        assert_eq!(ui::format_status_with_reason(599), "599");

        let rec = CaptureRecord {
            method: "POST".into(),
            url: "https://api.example.test/v1/items?a=1".into(),
            status_code: Some(200),
            request: Some(streamglass_core::HttpMessage {
                headers: vec![("content-type".into(), "application/json".into())],
                body: "{\"ok\":true}".into(),
                ..Default::default()
            }),
            response: Some(streamglass_core::HttpMessage {
                status_code: Some(200),
                headers: vec![("content-type".into(), "application/json".into())],
                body: "{\"id\":42}".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            crate::inspector::http_view::format_raw_request(&rec),
            "POST /v1/items?a=1 HTTP/1.1\ncontent-type: application/json\n\n{\"ok\":true}"
        );
        assert_eq!(
            crate::inspector::http_view::format_raw_response(&rec),
            "HTTP/1.1 200 OK\ncontent-type: application/json\n\n{\"id\":42}"
        );
        assert_eq!(response_format_badge(&rec), Some("JSON"));

        let dark = StreamglassPalette::dark();
        assert_eq!(summary_status_color(&rec, &dark), dark.q_ok);
        let mut r404 = rec.clone();
        r404.status_code = Some(404);
        assert_eq!(summary_status_color(&r404, &dark), dark.q_warn);
        let mut r500 = rec.clone();
        r500.status_code = Some(500);
        assert_eq!(summary_status_color(&r500, &dark), dark.danger);
        let mut r302 = rec.clone();
        r302.status_code = Some(302);
        assert_eq!(summary_status_color(&r302, &dark), dark.accent);

        let cookies = http_structure::parse_set_cookie(&[
            "__cf_bm=abc123; HttpOnly; SameSite=None; Partitioned; Secure; Path=/; Domain=www.example.com; Expires=Fri, 04 Dec 2026 07:40:27 GMT"
                .to_string(),
        ]);
        assert_eq!(cookies.len(), 1);
        assert_eq!(
            crate::inspector::http_view::set_cookie_attribute_rows(&cookies[0]),
            vec![
                ("HttpOnly", "True".to_string()),
                ("SameSite", "None".to_string()),
                ("Partitioned", "True".to_string()),
                ("Secure", "True".to_string()),
                ("Path", "/".to_string()),
                ("Domain", "www.example.com".to_string()),
                ("Expires", "Fri, 04 Dec 2026 07:40:27 GMT".to_string()),
            ]
        );
    }

    #[test]
    fn cycle_inspector_tab_wraps_in_both_directions() {
        assert_eq!(
            cycle_inspector_tab(InspectorTab::Overview, 1),
            InspectorTab::Request
        );
        assert_eq!(
            cycle_inspector_tab(InspectorTab::Console, 1),
            InspectorTab::Overview
        );
        assert_eq!(
            cycle_inspector_tab(InspectorTab::Overview, -1),
            InspectorTab::Console
        );
        assert_eq!(
            cycle_inspector_tab(InspectorTab::Response, -1),
            InspectorTab::Request
        );
    }
}
