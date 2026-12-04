//! Read-only inspector panel and detached inspector window.
//!
//! Strictly read-only: data comes from [`AppStore`] and [`crate::bridge::UiBackendBridge`] read
//! methods (`get_record_detail` / `get_codecs` / `export_record`), code panes mount with
//! `.readonly(true)`, and breakpoint/script editing opens separate windows via
//! [`crate::request_route`]. The only writes are the TLS allowlist quick actions (validated by the
//! engine via `settings_update`) and user-confirmed file exports.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::zoom::{self, px};
use gpui_kit::assets::IconName;
use gpui_kit::base::TextSelection;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, DragMoveEvent, ElementId, Entity,
    FontWeight, Image, ImageFormat, InteractiveElement as _, IntoElement, ParentElement as _,
    Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Window, anchored, canvas, deferred, div, point,
};
use streamglass_core::{CaptureRecord, PendingGate, SettingsUpdate, StateRow};

use super::code_view::{CodeViewer, CodeViewerEvent};
use super::http_structure::{self, ImagePreview, RequestStructure};
use super::http_view::MessageSide;
use super::{json_format, overview, sse_view, ui};
use crate::actions::{self, contexts};
use crate::bridge::{ExportKind, SettingsSection, SetupPage, Toast, UtilityWindowRoute};
use crate::components::{
    HoverExpandTracker, expand_icon_button, motion as ui_motion, schedule_collapse_cleanup,
    window_drag_root, window_header_frame,
};
use crate::menu::MenuWindowRole;
use crate::overlays::walkthrough;
use crate::prefs::InspectorPosition;
use crate::state::{AppStore, InspectorTab, StoreEvent, row_device_id};
use crate::theme::{
    ActiveStreamglassTheme, StreamglassPalette, ThemeMode, metrics, motion as theme_motion,
    typography,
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

#[derive(Clone, Copy)]
struct BelowSplitDrag;

struct BelowSplitGhost;

impl Render for BelowSplitGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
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

/// `SseEventList` state: how many of the newest events show, and which rows are expanded.
/// Only expanded rows own an editor; collapsing drops it, so long streams never leak editors.
pub(super) struct SseListState {
    pub(super) shown: usize,
    pub(super) expanded: BTreeMap<usize, Entity<CodeViewer>>,
}

impl Default for SseListState {
    fn default() -> Self {
        Self {
            shown: sse_view::PAGE,
            expanded: BTreeMap::new(),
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
    below_left_tab: InspectorTab,
    below_right_tab: InspectorTab,
    below_split_ratio: f32,
    below_split_dragging: bool,
    scroll: [ScrollHandle; 5],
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
    pub(super) sse_list: SseListState,
    pub(super) decode: DecodeState,
    export_open: bool,
    pub(super) busy: bool,
    pub(super) image: Option<CachedImage>,
    pub(super) request_structure: Option<(String, RequestStructure)>,
    pub(super) panel_width: Option<f32>,
    panel_origin_x: Option<f32>,
    header_hover: HoverExpandTracker,
    record_epoch: u64,
    tab_epoch: u64,
    last_sync: Option<InspectorSyncKey>,
    _ticker: Option<Task<()>>,
    _reload: Option<Task<()>>,
    _fetch: Option<Task<()>>,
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
        let viewer = |tab: InspectorTab, window: &mut Window, cx: &mut Context<Self>| {
            let parent_scroll = scroll[Self::tab_index(tab)].clone();
            cx.new(|cx| {
                let mut v = CodeViewer::new(window, cx);
                v.set_parent_scroll(parent_scroll);
                v
            })
        };
        let request_body = viewer(InspectorTab::Request, window, cx);
        let response_body = viewer(InspectorTab::Response, window, cx);
        let decoded_body = viewer(InspectorTab::Response, window, cx);
        let console = viewer(InspectorTab::Console, window, cx);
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
        let initial_tab = store.read(cx).inspector_tab;
        let below_left_tab = if is_below_left_tab(initial_tab) {
            initial_tab
        } else {
            InspectorTab::Overview
        };
        let below_right_tab = if !is_below_left_tab(initial_tab) {
            initial_tab
        } else {
            InspectorTab::Response
        };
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
            below_left_tab,
            below_right_tab,
            below_split_ratio: BELOW_SPLIT_DEFAULT,
            below_split_dragging: false,
            scroll,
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
            sse_list: SseListState::default(),
            decode: DecodeState::default(),
            export_open: false,
            busy: false,
            image: None,
            request_structure: None,
            panel_width: None,
            panel_origin_x: None,
            header_hover: HoverExpandTracker::default(),
            record_epoch: 0,
            tab_epoch: 0,
            last_sync: None,
            _ticker: None,
            _reload: None,
            _fetch: None,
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

    /// Returns `true` when docked below the traffic table (split 50:50 layout).
    fn is_below_split(&self, cx: &App) -> bool {
        !self.is_detached()
            && self.store.read(cx).prefs.inspector_position == InspectorPosition::Below
    }

    /// Switches the active inspector tab and lazily hydrates its viewers.
    pub fn select_tab(&mut self, tab: InspectorTab, window: &mut Window, cx: &mut Context<Self>) {
        self.export_open = false;
        if is_below_left_tab(tab) {
            self.below_left_tab = tab;
        } else {
            self.below_right_tab = tab;
        }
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
                self.tab_epoch = self.tab_epoch.wrapping_add(1);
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
        self.sse_list = SseListState::default();
        self.decode = DecodeState {
            generation: self.decode.generation + 1,
            ..DecodeState::default()
        };
        self.export_open = false;
        self.image = None;
        self.request_structure = None;
        self._reload = None;
        self._fetch = None;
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
    /// lazily only when the corresponding tab is active (both panes in below-docked split mode).
    fn hydrate_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.record.clone() else {
            return;
        };
        if record.kind == "tunnel" {
            return;
        }
        if self.is_below_split(cx) {
            let left = self.below_left_tab;
            let right = self.below_right_tab;
            self.hydrate_tab(&record, left, window, cx);
            self.hydrate_tab(&record, right, window, cx);
        } else {
            let tab = self.tab(cx);
            self.hydrate_tab(&record, tab, window, cx);
        }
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
                    let body = &request.body;
                    self.request_body.update(cx, |v, cx| {
                        v.show_body(Some(body), unavailable, content_type.as_deref(), window, cx)
                    });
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
                    let body = &response.body;
                    self.response_body.update(cx, |v, cx| {
                        v.show_body(Some(body), unavailable, content_type.as_deref(), window, cx)
                    });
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
        self.export_open = false;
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
        self.export_open = false;
        let Some(record) = self.display_record(cx) else {
            return;
        };
        if record.kind == "tunnel" || record.is_encrypted.unwrap_or(false) {
            return;
        }
        crate::workbench::common::export_bundle(vec![record.id.clone()], cx);
        cx.notify();
    }

    // --- rendering ------------------------------------------------------------------------

    fn render_header(
        &mut self,
        record: Option<&CaptureRecord>,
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
            buttons.push(
                header_button(
                    "inspector-right",
                    IconName::PanelRight,
                    "Right",
                    !hidden && layout_position == InspectorPosition::Right,
                    false,
                    &self.header_hover,
                    &palette,
                    cx,
                )
                .tooltip(|window, cx| Tooltip::new("Inspector on right").build(window, cx))
                .on_click(
                    cx.listener(|this, _, _, cx| {
                        this.choose_position(InspectorPosition::Right, cx)
                    }),
                )
                .into_any_element(),
            );
            buttons.push(
                header_button(
                    "inspector-below",
                    IconName::PanelBottom,
                    "Below",
                    !hidden && layout_position == InspectorPosition::Below,
                    false,
                    &self.header_hover,
                    &palette,
                    cx,
                )
                .tooltip(|window, cx| Tooltip::new("Inspector below").build(window, cx))
                .on_click(
                    cx.listener(|this, _, _, cx| {
                        this.choose_position(InspectorPosition::Below, cx)
                    }),
                )
                .into_any_element(),
            );
            buttons.push(
                header_button(
                    "inspector-detach",
                    IconName::ExternalLink,
                    "Window",
                    false,
                    !selected,
                    &self.header_hover,
                    &palette,
                    cx,
                )
                .tooltip(|window, cx| Tooltip::new("Detach inspector").build(window, cx))
                .when(selected, |b| {
                    b.on_click(cx.listener(|this, _, _, cx| this.detach(cx)))
                })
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
                    anchored().snap_to_window_with_margin(px(8.0)).child(
                        div()
                            .mt(px(28.0))
                            .w(px(170.0))
                            .p(px(4.0))
                            .flex()
                            .flex_col()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(palette.line.to_hsla())
                            .bg(palette.raised.to_hsla())
                            .shadow_md()
                            .children(items.into_iter().map(|(kind, label)| {
                                let enabled = exportable;
                                div()
                                    .id(SharedString::from(format!("export-{label}")))
                                    .px(px(8.0))
                                    .py(px(5.0))
                                    .rounded(px(5.0))
                                    .text_color(if enabled {
                                        palette.text.to_hsla()
                                    } else {
                                        palette.muted.to_hsla()
                                    })
                                    .when(enabled, |d| {
                                        d.cursor_pointer()
                                            .hover(|s| s.bg(palette.hover.to_hsla()))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                match kind {
                                                    Some(kind) => this.export(kind, window, cx),
                                                    None => this.export_bundle(cx),
                                                }
                                            }))
                                    })
                                    .child(label)
                            })),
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
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.export_open = !this.export_open;
                            cx.notify();
                        })),
                    )
                    .children(menu)
                    .into_any_element(),
            );
        }
        let title = if detached {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(typography::WINDOW_HEADER_TITLE))
                .font_weight(FontWeight::SEMIBOLD)
                .child("Inspector")
        } else {
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(palette.text_secondary.to_hsla())
                .font_weight(FontWeight::SEMIBOLD)
                .child("Inspector")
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
            .gap(px(8.0))
            .pr(px(8.0))
        } else {
            div()
                .id("inspector-pane-header")
                .h(px(metrics::PANE_TITLE_HEIGHT))
                .min_w_0()
                .overflow_hidden()
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .pl(px(12.0))
                .pr(px(8.0))
                .border_b_1()
                .border_color(palette.line.to_hsla())
        };
        header
            .child(title)
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(2.0))
                    .children(buttons),
            )
            .into_any_element()
    }

    fn render_summary(&self, record: &CaptureRecord, cx: &App) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let tunnel = record.kind == "tunnel";
        let status: AnyElement = if tunnel {
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(ui::icon(IconName::LockKeyhole, 11.0, palette.muted))
                .child(ui::selectable_text(
                    "insp-summary-status",
                    if record.state == "interrupted" {
                        "Interrupted"
                    } else {
                        "Encrypted"
                    },
                ))
                .into_any_element()
        } else {
            let text = record
                .status_code
                .map(|s| s.to_string())
                .or_else(|| (!record.state.is_empty()).then(|| record.state.clone()))
                .unwrap_or_else(|| "Pending".into());
            ui::selectable_text("insp-summary-status", text).into_any_element()
        };
        let status_color = if tunnel {
            palette.muted
        } else {
            palette.status_color(record.status_code)
        };
        let warning = record.capture_warning.as_ref().map(|warning| {
            let suffix = if record.events.is_empty() {
                String::new()
            } else {
                format!(
                    " Showing {} of {} events.",
                    record.events.len(),
                    record.event_count
                )
            };
            ui::selectable_muted(
                "insp-summary-warning",
                format!("{warning}{suffix}"),
                &palette,
            )
            .into_any_element()
        });
        ui_motion::fade_in(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .px(px(12.0))
                .pt(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.0))
                        .child(ui::pill(
                            ui::selectable_text(
                                "insp-summary-method",
                                SharedString::from(record.method.clone()),
                            ),
                            palette.accent,
                            &palette,
                        ))
                        .child(ui::pill(status, status_color, &palette)),
                )
                .child(
                    ui::selectable_text("insp-summary-url", SharedString::from(record.url.clone()))
                        .mt(px(4.0))
                        .text_size(px(typography::BASE)),
                )
                .children(warning),
            ElementId::NamedInteger("inspector-summary-anim".into(), self.record_epoch),
            theme_motion::DETAILS_MS,
        )
        .into_any_element()
    }

    fn render_tabs(
        &self,
        record: &CaptureRecord,
        tab: InspectorTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tabs: &[InspectorTab] = if record.kind == "tunnel" {
            &[InspectorTab::Overview]
        } else {
            &InspectorTab::ALL
        };
        self.render_tabs_for("inspector-tabs", tabs, record, tab, cx)
    }

    fn render_tabs_for(
        &self,
        id: &'static str,
        tabs: &[InspectorTab],
        record: &CaptureRecord,
        active: InspectorTab,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let selected = tabs.iter().position(|t| *t == active).unwrap_or(0);
        let events = record.events.len();
        let bar = TabBar::new(id)
            .underline()
            .selected_index(selected)
            .text_size(px(typography::INSPECTOR_TAB))
            .children(tabs.iter().map(|t| {
                let mut tab = Tab::new().label(t.label()).cursor_pointer();
                if *t == InspectorTab::Events && events > 0 {
                    tab = tab.suffix(
                        div()
                            .ml(px(4.0))
                            .text_size(px(10.0))
                            .text_color(palette.muted.to_hsla())
                            .child(events.to_string()),
                    );
                }
                tab
            }))
            .on_click({
                let tabs = tabs.to_vec();
                cx.listener(move |this, index: &usize, window, cx| {
                    if let Some(tab) = tabs.get(*index) {
                        this.select_tab(*tab, window, cx);
                    }
                })
            });
        div()
            .flex_none()
            .px(px(8.0))
            .pt(px(6.0))
            .child(bar)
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
                    .gap(px(6.0))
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
                InspectorTab::Events => self.render_events(record, cx),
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
            .pt(px(10.0))
            .px(px(12.0))
            .pb(px(16.0))
            .child(ui_motion::fade_slide_up(
                div().flex().flex_col().gap(px(8.0)).children(children),
                ElementId::NamedInteger(
                    SharedString::from(format!("inspector-tab-anim-{index}")),
                    self.tab_epoch,
                ),
                6.0,
                theme_motion::DETAILS_MS,
            ))
            .into_any_element()
    }

    /// Below-docked split view: 50:50 resizable horizontal split with Overview/Request on the
    /// left and Response/Events/Console on the right.
    fn render_below_split(
        &mut self,
        record: &CaptureRecord,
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
                    .px(px(12.0))
                    .pt(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .children(banners)
                    .into_any_element(),
            );
        }

        let left_tab = self.below_left_tab;
        let right_tab = self.below_right_tab;
        let left_tabs = self.render_tabs_for(
            "inspector-tabs-left",
            &BELOW_LEFT_TABS,
            record,
            left_tab,
            cx,
        );
        let right_tabs = self.render_tabs_for(
            "inspector-tabs-right",
            &BELOW_RIGHT_TABS,
            record,
            right_tab,
            cx,
        );
        let left_content = self.render_content(record, left_tab, false, window, cx);
        let right_content = self.render_content(record, right_tab, false, window, cx);

        let mut left_pane = div()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(left_tabs)
            .child(left_content);
        if let Some(total_w) = self.panel_width.filter(|w| *w > BELOW_SPLIT_HANDLE_PX) {
            left_pane = left_pane
                .flex_none()
                .w(px(below_left_width_px(self.below_split_ratio, total_w)));
        } else {
            left_pane = left_pane.flex_1();
        }

        let accent = palette.accent.to_hsla();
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
            .child(right_tabs)
            .child(right_content);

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
    let color = if disabled {
        palette.muted.opacity(0.5)
    } else if active {
        palette.text
    } else {
        palette.text_secondary
    };
    let hovered = hover.is_hovered(id) && !disabled;
    expand_icon_button(id, icon, color, active, hovered, disabled, palette)
        .text_size(px(11.0))
        .on_hover(cx.listener(move |this, hovered: &bool, window, cx| {
            let want = *hovered && !disabled;
            if this
                .header_hover
                .set_hovered(id, want, Some(window.mouse_position()))
            {
                if this.header_hover.collapsing_count() > 0 {
                    schedule_collapse_cleanup(cx, |view| &mut view.header_hover);
                }
                cx.notify();
            }
        }))
        .children(
            (!disabled)
                .then(|| hover.render_label(id, label, 5.0, 11.0, FontWeight::MEDIUM))
                .flatten(),
        )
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
        let tab = self.tab(cx);
        let header = self.render_header(record.as_deref(), cx);
        let below_split = self.is_below_split(cx);
        let body: Vec<AnyElement> = match &record {
            Some(record) if below_split && record.kind != "tunnel" => {
                let mut out = vec![self.render_summary(record, cx)];
                out.extend(self.render_below_split(record, window, cx));
                out
            }
            Some(record) => {
                let tab = if record.kind == "tunnel" {
                    InspectorTab::Overview
                } else {
                    tab
                };
                vec![
                    self.render_summary(record, cx),
                    self.render_tabs(record, tab, cx),
                    self.render_content(record, tab, true, window, cx),
                ]
            }
            None => vec![
                ui::empty_state(
                    IconName::Braces,
                    Some("Inspect a request"),
                    "Select a request.",
                    &palette,
                )
                .flex_1()
                .into_any_element(),
            ],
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
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let w = zoom::logical(bounds.size.width);
                        let ox = zoom::logical(bounds.origin.x);
                        entity.update(cx, |this, cx| {
                            let w_changed = this
                                .panel_width
                                .is_none_or(|prev| (prev - w).abs() > 0.5);
                            let ox_changed = this
                                .panel_origin_x
                                .is_none_or(|prev| (prev - ox).abs() > 0.5);
                            if w_changed || ox_changed {
                                this.panel_width = Some(w);
                                this.panel_origin_x = Some(ox);
                                cx.notify();
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(header)
            .children(body)
            .when(!self.is_detached(), |el| {
                el.child(walkthrough::walkthrough_target(
                    walkthrough::targets::INSPECTOR,
                ))
            })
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

        let diff_side =
            image_cache_key("rec-1", MessageSide::Request, &large_a, Some("image/png"));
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

        let diff_ct = image_cache_key(
            "rec-1",
            MessageSide::Response,
            &large_a,
            Some("image/jpeg"),
        );
        assert_ne!(k1, diff_ct);
    }

    #[test]
    fn below_split_partitions_tabs_and_clamps_ratio() {
        assert_eq!(BELOW_LEFT_TABS, [InspectorTab::Overview, InspectorTab::Request]);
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
    }
}
