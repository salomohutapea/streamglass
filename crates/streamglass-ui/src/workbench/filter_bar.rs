//! Traffic pane filter rows (spec §3.A "Traffic pane" 1-4, `F/FilterBar.tsx`, `F/QuickFilters.tsx`):
//!
//! 1. Domain chip (`Domain: host[path]`, 24% accent, ×) while a domain filter is set.
//! 2. Quick-filter strip (no wrap, ‹ › scroll buttons): All · HTTP HTTPS SSE · content types ·
//!    1xx–5xx · TLS errors (OR within a group, AND across groups), then the fixed end group:
//!    Saved filters selector, Columns, and "Show inspector" while the inspector is hidden.
//! 3. The ⌘F filter bar: scope (URL / Request / Response / SSE events), match mode, text (max 1024,
//!    spinner while searching, × clear), "+" (up to 8 conditions), × "Clear and close (Esc)", and
//!    the extra AND/OR condition rows. Engine search runs 250ms after typing.
//! 4. "Showing N of M · …" summary with "Clear all", plus the incomplete-retained-content warning.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use crate::zoom::{fixed_px, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels, Render,
    ScrollHandle, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task,
    Toggled, Window, div, linear_color_stop, linear_gradient, point,
};
use streamglass_core::{SavedFilter, StateRow};

use super::common::{self, TooltipText as _, icon};
use super::toolbar::{close_filter, search_filter_active};
use crate::actions::{AddFilterCondition, DismissFilter, contexts};
use crate::bridge::ToolId;
use crate::components::{
    GlassSpec, fade_slide_down, focusable_button, focusable_button_inset, glass, glass_capsule,
    glass_scope_begin, glass_scope_sweep,
};
use crate::prefs::InspectorPosition;
use crate::state::{
    ActiveOverlay, AppStore, ContentType, DomainFilter, ExtraCondition, Joiner, Library,
    MAX_EXTRA_CONDITIONS, MatchMode, Protocol, QuickFilters, SearchScope, StoreEvent,
    TrafficFilters,
};
use crate::theme::{
    ActiveStreamglassTheme, Color, StreamglassPalette, alpha, metrics, motion, radii, space,
    typography,
};

/// Filter text limit (`maxLength={1024}`).
pub const MAX_QUERY_CHARS: usize = 1024;

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

pub fn clamp_query(text: &str) -> String {
    text.chars().take(MAX_QUERY_CHARS).collect()
}

pub fn scope_from_api(value: &str) -> SearchScope {
    SearchScope::ALL
        .into_iter()
        .find(|s| s.as_api() == value)
        .unwrap_or_default()
}

pub fn mode_from_api(value: &str) -> MatchMode {
    MatchMode::ALL
        .into_iter()
        .find(|m| m.as_api() == value)
        .unwrap_or_default()
}

pub fn joiner_from_api(value: &str) -> Joiner {
    if value.eq_ignore_ascii_case("or") {
        Joiner::Or
    } else {
        Joiner::And
    }
}

pub fn library_from_api(value: &str) -> Library {
    match value {
        "sse" => Library::Sse,
        "pinned" => Library::Pinned,
        "saved" => Library::Saved,
        _ => Library::All,
    }
}

pub fn library_as_api(library: Library) -> &'static str {
    match library {
        Library::All => "all",
        Library::Sse => "sse",
        Library::Pinned => "pinned",
        Library::Saved => "saved",
    }
}

pub fn protocol_from_label(value: &str) -> Option<Protocol> {
    Protocol::ALL
        .into_iter()
        .find(|p| p.label().eq_ignore_ascii_case(value))
}

/// `normalizeExtraConditions`: at most 7 rows.
pub fn conditions_from_view(view: &SavedFilter) -> Vec<ExtraCondition> {
    view.conditions
        .iter()
        .flatten()
        .take(MAX_EXTRA_CONDITIONS)
        .map(|c| ExtraCondition {
            joiner: joiner_from_api(&c.joiner),
            scope: scope_from_api(&c.scope),
            mode: mode_from_api(&c.mode),
            text: clamp_query(&c.filter),
        })
        .collect()
}

/// `applySavedView`: replaces text, scope, mode, conditions, quick filters, device, app and
/// library. Domain and the TLS-errors pill are left alone, as in the renderer.
pub fn apply_saved_view(filters: &mut TrafficFilters, view: &SavedFilter) {
    filters.applied_view_id = Some(view.id.clone());
    let search = &mut filters.search;
    search.text = clamp_query(&view.filter);
    search.scope = scope_from_api(&view.scope);
    search.mode = mode_from_api(&view.mode);
    search.conditions = conditions_from_view(view);
    if !search.any_conditions() {
        search.clear_results();
    }
    filters.quick.protocols = view
        .protocols
        .iter()
        .filter_map(|p| protocol_from_label(p))
        .collect();
    filters.quick.statuses = view
        .statuses
        .iter()
        .copied()
        .filter(|s| (1..=5).contains(s))
        .collect();
    filters.quick.content_types = view
        .content_types
        .iter()
        .flatten()
        .filter_map(|t| ContentType::parse(t))
        .collect();
    filters.device = Some(view.device.clone()).filter(|d| !d.is_empty() && d != "all");
    filters.application = view.application.clone().filter(|a| !a.is_empty());
    filters.library = library_from_api(&view.library);
}

#[derive(Debug, PartialEq, Eq)]
struct NormalizedView {
    filter: String,
    scope: String,
    mode: String,
    conditions: Vec<(String, String, String, String)>,
    content_types: Vec<String>,
    protocols: Vec<String>,
    statuses: Vec<u8>,
    device: String,
    application: Option<String>,
    library: String,
}

fn normalize_view(view: &SavedFilter) -> NormalizedView {
    let mut content_types: Vec<String> = view.content_types.clone().unwrap_or_default();
    content_types.sort();
    let mut protocols = view.protocols.clone();
    protocols.sort();
    let mut statuses = view.statuses.clone();
    statuses.sort();
    NormalizedView {
        filter: view.filter.clone(),
        scope: view.scope.clone(),
        mode: view.mode.clone(),
        conditions: conditions_from_view(view)
            .into_iter()
            .map(|c| {
                (
                    c.joiner.as_api().into(),
                    c.scope.as_api().into(),
                    c.mode.as_api().into(),
                    c.text,
                )
            })
            .collect(),
        content_types,
        protocols,
        statuses,
        device: if view.device.is_empty() {
            "all".into()
        } else {
            view.device.clone()
        },
        application: view.application.clone().filter(|a| !a.is_empty()),
        library: if view.library.is_empty() {
            "all".into()
        } else {
            view.library.clone()
        },
    }
}

/// The current table filters expressed as a saved view (`currentToolsView`).
pub fn current_view(filters: &TrafficFilters) -> SavedFilter {
    let search = &filters.search;
    SavedFilter {
        id: String::new(),
        name: String::new(),
        filter: search.text.clone(),
        scope: search.scope.as_api().into(),
        mode: search.mode.as_api().into(),
        protocols: filters
            .quick
            .protocols
            .iter()
            .map(|p| p.label().to_string())
            .collect(),
        statuses: filters.quick.statuses.clone(),
        device: filters.device.clone().unwrap_or_else(|| "all".into()),
        application: filters.application.clone(),
        library: library_as_api(filters.library).into(),
        conditions: Some(
            search
                .conditions
                .iter()
                .map(|c| streamglass_core::SearchCondition {
                    joiner: c.joiner.as_api().into(),
                    scope: c.scope.as_api().into(),
                    mode: c.mode.as_api().into(),
                    filter: c.text.clone(),
                })
                .collect(),
        ),
        content_types: Some(
            filters
                .quick
                .content_types
                .iter()
                .map(|t| t.as_str().to_string())
                .collect(),
        ),
    }
}

/// `viewMatches`.
pub fn view_matches(view: &SavedFilter, filters: &TrafficFilters) -> bool {
    normalize_view(view) == normalize_view(&current_view(filters))
}

/// `matchingViewId`: the applied view while it still matches, else the first matching one.
pub fn matching_view_id(views: &[SavedFilter], filters: &TrafficFilters) -> Option<String> {
    if let Some(applied) = filters
        .applied_view_id
        .as_ref()
        .and_then(|id| views.iter().find(|v| &v.id == id))
        && view_matches(applied, filters)
    {
        return Some(applied.id.clone());
    }
    views
        .iter()
        .find(|v| view_matches(v, filters))
        .map(|v| v.id.clone())
}

/// "Showing N of M" prefix of the summary line.
pub fn summary_prefix(shown: usize, total: usize) -> String {
    format!("Showing {shown} of {total}")
}

/// Quick-filter "All" is pressed when no group has a selection.
pub fn quick_all_pressed(quick: &QuickFilters) -> bool {
    quick.is_empty()
}

/// Horizontal scroll target for the quick-filter chevrons (`max(160, width × .65)`).
/// GPUI scroll offsets are ≤ 0; `max_offset` is the positive scrollable extent.
pub fn quick_scroll_target(
    offset_x: f32,
    viewport_width: f32,
    max_offset_x: f32,
    direction: f32,
) -> f32 {
    let step = (viewport_width * 0.65).max(160.);
    (offset_x - direction * step).clamp(-max_offset_x.max(0.), 0.)
}

/// Live match counts for quick-filter pills over the current non-quick filter scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuickFilterCounts {
    pub http: usize,
    pub https: usize,
    pub sse: usize,
    pub content_types: [usize; 8],
    pub statuses: [usize; 5],
    pub tls_errors: usize,
}

const fn content_type_index(content_type: ContentType) -> usize {
    match content_type {
        ContentType::Json => 0,
        ContentType::Form => 1,
        ContentType::Xml => 2,
        ContentType::Js => 3,
        ContentType::Css => 4,
        ContentType::Document => 5,
        ContentType::Media => 6,
        ContentType::Other => 7,
    }
}

impl QuickFilterCounts {
    #[must_use]
    pub fn protocol(self, protocol: Protocol) -> usize {
        match protocol {
            Protocol::Http => self.http,
            Protocol::Https => self.https,
            Protocol::Sse => self.sse,
        }
    }

    #[must_use]
    pub fn content_type(self, content_type: ContentType) -> usize {
        self.content_types[content_type_index(content_type)]
    }

    #[must_use]
    pub fn status(self, digit: u8) -> usize {
        if (1..=5).contains(&digit) {
            self.statuses[(digit - 1) as usize]
        } else {
            0
        }
    }

    #[must_use]
    pub fn tls_errors(self) -> usize {
        self.tls_errors
    }
}

/// Compute quick-filter pill counts in a single pass over `rows`.
pub fn compute_quick_filter_counts<'a>(
    rows: impl IntoIterator<Item = &'a StateRow>,
) -> QuickFilterCounts {
    let mut counts = QuickFilterCounts::default();
    for row in rows {
        let proto = crate::state::protocol(row);
        match proto {
            Protocol::Http => counts.http += 1,
            Protocol::Https => counts.https += 1,
            Protocol::Sse => {}
        }
        if proto == Protocol::Sse || crate::state::is_sse(row) {
            counts.sse += 1;
        }
        for ct in crate::state::record_content_types(row) {
            counts.content_types[content_type_index(ct)] += 1;
        }
        if let Some(digit) = crate::state::status_class(row)
            && (1..=5).contains(&digit)
        {
            counts.statuses[(digit - 1) as usize] += 1;
        }
        if row.tls_failure.is_some() {
            counts.tls_errors += 1;
        }
    }
    counts
}

/// Compute quick-filter pill counts over the rows visible under every non-quick filter
/// (domain, hidden hosts, application, device, library, search, and pending delete).
pub fn compute_quick_filter_counts_for_store(store: &AppStore) -> QuickFilterCounts {
    let hidden_hosts: HashSet<&str> = store
        .prefs
        .hidden_domains
        .iter()
        .map(String::as_str)
        .collect();
    let hidden_rows: HashSet<&str> = store
        .pending_delete
        .as_ref()
        .map(|p| p.ids.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let f = &store.filters;
    let search_constrains = f.search.any_conditions() && !f.search.is_initial_pending();

    compute_quick_filter_counts(
        store
            .snapshot
            .records
            .iter()
            .map(Arc::as_ref)
            .filter(|row| {
                !hidden_rows.contains(row.id.as_str())
                    && crate::state::matches_domain(row, f.domain.as_ref())
                    && (hidden_hosts.is_empty()
                        || !hidden_hosts
                            .contains(crate::state::record_host_segments(row).0.as_str()))
                    && f.application.as_ref().is_none_or(|app| {
                        crate::state::record_application_id(row).as_ref() == Some(app)
                    })
                    && f.device
                        .as_deref()
                        .is_none_or(|d| crate::state::row_device_id(row) == d)
                    && crate::state::matches_library(row, f.library)
                    && (!search_constrains
                        || f.search
                            .matching_ids
                            .as_ref()
                            .is_some_and(|ids| ids.contains(&row.id)))
            }),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuickCountsKey {
    revision: u64,
    records_ptr: usize,
    records_len: usize,
    library_counts: (usize, usize, usize, usize),
    pending_delete: Option<(u64, usize)>,
    hidden_domains: Vec<String>,
    library: Library,
    device: Option<String>,
    application: Option<String>,
    domain: Option<DomainFilter>,
    search_constrains: bool,
    search_matching_ids: Option<HashSet<String>>,
}

impl QuickCountsKey {
    fn from_store(s: &AppStore) -> Self {
        let search_constrains =
            s.filters.search.any_conditions() && !s.filters.search.is_initial_pending();
        Self {
            revision: s.snapshot.revision,
            records_ptr: Arc::as_ptr(&s.snapshot.records) as usize,
            records_len: s.snapshot.records.len(),
            library_counts: s.library_counts(),
            pending_delete: s.pending_delete.as_ref().map(|p| (p.tick, p.ids.len())),
            hidden_domains: s.prefs.hidden_domains.clone(),
            library: s.filters.library,
            device: s.filters.device.clone(),
            application: s.filters.application.clone(),
            domain: s.filters.domain.clone(),
            search_constrains,
            search_matching_ids: search_constrains
                .then(|| s.filters.search.matching_ids.clone())
                .flatten(),
        }
    }

    fn matches(&self, s: &AppStore) -> bool {
        let search_constrains =
            s.filters.search.any_conditions() && !s.filters.search.is_initial_pending();
        let pending_delete = s.pending_delete.as_ref().map(|p| (p.tick, p.ids.len()));
        let matching_ids = if search_constrains {
            s.filters.search.matching_ids.as_ref()
        } else {
            None
        };
        self.revision == s.snapshot.revision
            && self.records_ptr == Arc::as_ptr(&s.snapshot.records) as usize
            && self.records_len == s.snapshot.records.len()
            && self.library_counts == s.library_counts()
            && self.pending_delete == pending_delete
            && self.hidden_domains == s.prefs.hidden_domains
            && self.library == s.filters.library
            && self.device == s.filters.device
            && self.application == s.filters.application
            && self.domain == s.filters.domain
            && self.search_constrains == search_constrains
            && self.search_matching_ids.as_ref() == matching_ids
    }
}

/// Parameters for a newly scheduled engine search task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchStart {
    pub generation: u64,
    pub request: crate::bridge::SearchRequest,
    /// Only `true` when the user changed the query/filters (never on background traffic refreshes).
    pub show_indicator_after_delay: bool,
}

/// Outcome of folding a completed engine search into [`crate::state::SearchState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchCompletion {
    /// Whether any observable search field changed and views should be notified.
    pub store_changed: bool,
    /// Whether newer traffic arrived while the search was running and needs a silent re-run.
    pub needs_background_rerun: bool,
}

/// Pure scheduling state machine for debounced engine searches and delayed searching indicators.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SearchScheduleState {
    pub generation: u64,
    pub scheduled: Option<crate::bridge::SearchRequest>,
    pub in_flight: bool,
    pub is_user_change: bool,
    pub last_revision: u64,
    pub started_revision: u64,
}

impl SearchScheduleState {
    #[must_use]
    pub fn new(initial_revision: u64) -> Self {
        Self {
            last_revision: initial_revision,
            ..Self::default()
        }
    }

    /// Decide whether store sync requires scheduling or cancelling a search.
    pub fn needs_schedule(
        &mut self,
        revision: u64,
        active: bool,
        request: &crate::bridge::SearchRequest,
    ) -> bool {
        let new_traffic = revision != self.last_revision;
        self.last_revision = revision;
        if active {
            self.scheduled.as_ref() != Some(request) || (new_traffic && !self.in_flight)
        } else {
            self.scheduled.is_some()
        }
    }

    /// Begin a search (or clear results if no conditions remain). Returns `(start, store_changed)`.
    pub fn begin(
        &mut self,
        search: &mut crate::state::SearchState,
        revision: u64,
    ) -> (Option<SearchStart>, bool) {
        self.generation = self.generation.wrapping_add(1);
        if !search.any_conditions() {
            self.scheduled = None;
            self.in_flight = false;
            self.is_user_change = false;
            let had_state = search.matching_ids.is_some()
                || search.settled_request.is_some()
                || search.searching
                || search.warning.is_some()
                || search.error.is_some();
            search.clear_results();
            return (None, had_state);
        }
        let request = search.request();
        let is_user_change = !search.is_settled_for_current();
        self.scheduled = Some(request.clone());
        self.in_flight = true;
        self.is_user_change = is_user_change;
        self.started_revision = revision;
        // Never flash the searching indicator immediately; reset if an earlier slow query set it.
        let store_changed = std::mem::replace(&mut search.searching, false);
        (
            Some(SearchStart {
                generation: self.generation,
                request,
                show_indicator_after_delay: is_user_change,
            }),
            store_changed,
        )
    }

    /// Fire when the indicator delay elapses after a search begins executing.
    /// Returns `true` iff `search.searching` transitioned `false -> true`.
    pub fn on_indicator_delay_elapsed(
        &self,
        generation: u64,
        search: &mut crate::state::SearchState,
    ) -> bool {
        if self.generation != generation
            || !self.in_flight
            || !self.is_user_change
            || !search.any_conditions()
            || search.is_settled_for_current()
            || search.searching
        {
            return false;
        }
        search.searching = true;
        true
    }

    /// Fold a finished search response for `generation` into `search`.
    pub fn complete(
        &mut self,
        generation: u64,
        sent: crate::bridge::SearchRequest,
        result: Result<crate::bridge::SearchResponse, String>,
        search: &mut crate::state::SearchState,
    ) -> SearchCompletion {
        if self.generation == generation {
            self.in_flight = false;
        }
        if search.request() != sent {
            return SearchCompletion {
                store_changed: false,
                needs_background_rerun: false,
            };
        }
        let store_changed = search.apply_result(sent, result);
        let needs_background_rerun =
            self.generation == generation && self.last_revision != self.started_revision;
        SearchCompletion {
            store_changed,
            needs_background_rerun,
        }
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

pub struct FilterBar {
    store: Entity<AppStore>,
    query: Entity<InputState>,
    conditions: Vec<Entity<InputState>>,
    quick_scroll: ScrollHandle,
    last_quick_max_x: f32,
    hover: common::HoverExpandTracker,
    columns_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    search_task: Option<Task<()>>,
    search_indicator_task: Option<Task<()>>,
    schedule: SearchScheduleState,
    quick_counts: Option<(QuickCountsKey, QuickFilterCounts)>,
    _subscriptions: Vec<Subscription>,
    condition_subscriptions: Vec<Subscription>,
}

impl FilterBar {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let scope = store.read(cx).filters.search.scope;
        let query = cx.new(|cx| InputState::new(window, cx).placeholder(scope.placeholder()));
        let mut subscriptions =
            vec![
                cx.subscribe_in(&store, window, |this, _, event: &StoreEvent, window, cx| {
                    if matches!(event, StoreEvent::Changed) {
                        this.sync_from_store(window, cx);
                        cx.notify();
                    }
                }),
            ];
        subscriptions.push(cx.subscribe_in(
            &query,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let raw = input.read(cx).value().to_string();
                    let text = clamp_query(&raw);
                    if text != raw {
                        input.update(cx, |i, cx| i.set_value(text.clone(), window, cx));
                    }
                    this.update_search(cx, |s| s.text = text);
                }
                InputEvent::Focus | InputEvent::Blur => cx.notify(),
                _ => {}
            },
        ));
        let last_revision = store.read(cx).snapshot.revision;
        let mut this = Self {
            store,
            query,
            conditions: Vec::new(),
            quick_scroll: ScrollHandle::new(),
            last_quick_max_x: 0.0,
            hover: common::HoverExpandTracker::calm(),
            columns_bounds: Rc::new(Cell::new(None)),
            search_task: None,
            search_indicator_task: None,
            schedule: SearchScheduleState::new(last_revision),
            quick_counts: None,
            _subscriptions: subscriptions,
            condition_subscriptions: Vec::new(),
        };
        this.sync_from_store(window, cx);
        this
    }

    /// Memoized quick-filter pill counts for the current traffic revision and non-quick filter
    /// scope. Never scans rows during `render`.
    fn quick_filter_counts(&self) -> Option<QuickFilterCounts> {
        self.quick_counts.as_ref().map(|(_, counts)| *counts)
    }

    fn refresh_quick_counts(&mut self, cx: &App) {
        let s = self.store.read(cx);
        if self
            .quick_counts
            .as_ref()
            .is_some_and(|(k, _)| k.matches(s))
        {
            return;
        }
        let key = QuickCountsKey::from_store(s);
        let counts = compute_quick_filter_counts_for_store(s);
        self.quick_counts = Some((key, counts));
    }

    /// ⌘F: open the bar, focus and select the text.
    pub fn open_and_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        common::update_store(cx, false, |s, _| s.filters.search.open = true);
        self.query.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    }

    /// Esc in the bar: clear the text first, then close (`FilterBar.tsx`).
    pub fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text_empty = self.store.read(cx).filters.search.text.is_empty();
        if text_empty {
            common::update_store(cx, false, |s, _| close_filter(s));
            window.focus_prev(cx);
        } else {
            self.update_search(cx, |s| s.text.clear());
            self.query
                .update(cx, |i, cx| i.set_value(String::new(), window, cx));
        }
    }

    pub fn add_condition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let added = common::update_store(cx, false, |s, _| s.filters.search.add_condition());
        if added {
            self.sync_from_store(window, cx);
            if let Some(input) = self.conditions.last() {
                input.update(cx, |i, cx| i.focus(window, cx));
            }
        }
    }

    fn remove_condition(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.update_search(cx, |s| {
            if index < s.conditions.len() {
                s.conditions.remove(index);
            }
        });
        self.sync_from_store(window, cx);
    }

    /// Mutate the search state, then schedule the debounced engine search.
    fn update_search(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut crate::state::SearchState),
    ) {
        common::update_store(cx, false, |s, _| {
            f(&mut s.filters.search);
            s.filters.search.open = true;
        });
        self.schedule_search(cx);
    }

    fn schedule_search(&mut self, cx: &mut Context<Self>) {
        self.search_task = None;
        self.search_indicator_task = None;
        let revision = self.store.read(cx).snapshot.revision;
        let start = self.store.update(cx, |s, cx| {
            let (start, changed) = self.schedule.begin(&mut s.filters.search, revision);
            if changed {
                cx.emit(StoreEvent::Changed);
                cx.notify();
            }
            start
        });
        let Some(start) = start else {
            return;
        };
        let generation = start.generation;
        let request = start.request;
        let show_indicator = start.show_indicator_after_delay;
        self.search_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(motion::SEARCH_DEBOUNCE_MS))
                .await;
            let Ok(bridge) = this.update(cx, |this, cx| {
                if show_indicator {
                    this.search_indicator_task = Some(cx.spawn(async move |this, cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(motion::SEARCH_INDICATOR_DELAY_MS))
                            .await;
                        let _ = this.update(cx, |this, cx| {
                            this.search_indicator_task = None;
                            this.store.update(cx, |s, cx| {
                                if this
                                    .schedule
                                    .on_indicator_delay_elapsed(generation, &mut s.filters.search)
                                {
                                    cx.emit(StoreEvent::Changed);
                                    cx.notify();
                                }
                            });
                        });
                    }));
                }
                crate::bridge(cx)
            }) else {
                return;
            };
            let sent = request.clone();
            let result = cx
                .background_spawn(async move { bridge.search(request).map_err(|e| e.to_string()) })
                .await;
            this.update(cx, |this, cx| {
                if this.schedule.generation == generation {
                    this.search_task = None;
                    this.search_indicator_task = None;
                }
                let completion = this.store.update(cx, |s, cx| {
                    let completion =
                        this.schedule
                            .complete(generation, sent, result, &mut s.filters.search);
                    if completion.store_changed {
                        cx.emit(StoreEvent::Changed);
                        cx.notify();
                    }
                    completion
                });
                if completion.needs_background_rerun {
                    this.schedule_search(cx);
                }
            })
            .ok();
        }));
    }

    /// Mirror externally driven changes (saved views, Clear all, close) into the inputs, and
    /// re-run the search when new traffic arrives while a query is active.
    fn sync_from_store(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, scope, conditions, revision, active, request) = {
            let s = self.store.read(cx);
            let search = &s.filters.search;
            (
                search.text.clone(),
                search.scope,
                search.conditions.clone(),
                s.snapshot.revision,
                search.any_conditions(),
                search.request(),
            )
        };
        if self.query.read(cx).value().as_ref() != text {
            self.query.update(cx, |i, cx| i.set_value(text, window, cx));
        }
        if self.query.read(cx).presentation().placeholder().as_ref() != scope.placeholder() {
            self.query.update(cx, |i, cx| {
                i.set_placeholder(scope.placeholder(), window, cx)
            });
        }
        while self.conditions.len() > conditions.len() {
            self.conditions.pop();
            self.condition_subscriptions.pop();
        }
        while self.conditions.len() < conditions.len() {
            let index = self.conditions.len();
            let input = cx.new(|cx| InputState::new(window, cx));
            let sub = cx.subscribe_in(
                &input,
                window,
                move |this, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let raw = input.read(cx).value().to_string();
                        let text = clamp_query(&raw);
                        if text != raw {
                            input.update(cx, |i, cx| i.set_value(text.clone(), window, cx));
                        }
                        this.update_search(cx, |s| {
                            if let Some(c) = s.conditions.get_mut(index) {
                                c.text = text;
                            }
                        });
                    }
                    InputEvent::Focus | InputEvent::Blur => cx.notify(),
                    _ => {}
                },
            );
            self.condition_subscriptions.push(sub);
            self.conditions.push(input);
        }
        for (input, condition) in self.conditions.iter().zip(&conditions) {
            if input.read(cx).value().as_ref() != condition.text {
                let text = condition.text.clone();
                input.update(cx, |i, cx| i.set_value(text, window, cx));
            }
            let placeholder = condition.scope.placeholder();
            if input.read(cx).presentation().placeholder().as_ref() != placeholder {
                input.update(cx, |i, cx| i.set_placeholder(placeholder, window, cx));
            }
        }
        self.refresh_quick_counts(cx);
        if self.schedule.needs_schedule(revision, active, &request) {
            self.schedule_search(cx);
        }
    }

    // --- rendering ------------------------------------------------------------------------

    fn render_domain_chip(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let domain = self.store.read(cx).filters.domain.clone()?;
        let domain_label = domain.label();
        let hover_bg = palette.hover.to_hsla();
        let press_bg = palette.selection.opacity(0.45).to_hsla();
        Some(fade_slide_down(
            div()
                .flex()
                .flex_none()
                .min_w_0()
                .items_center()
                .px(px(space::LG))
                .pt(px(space::SM))
                .child(
                    div()
                        .id("domain-chip")
                        .min_w_0()
                        .max_w_full()
                        .flex()
                        .items_center()
                        .gap(px(space::SM))
                        .pl(px(space::MD))
                        .pr(px(space::XS))
                        .h(px(24.))
                        .rounded_full()
                        .border_1()
                        .border_color(palette.accent.mix(Color::TRANSPARENT, 40.0).to_hsla())
                        .bg(palette.domain_chip_fill().to_hsla())
                        .text_size(px(typography::BADGE))
                        .text_color(palette.text.to_hsla())
                        .tooltip_text(format!("Domain filter: {domain_label}"))
                        .child(icon(IconName::Globe, 12., palette.accent))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(format!("Domain: {domain_label}"))),
                        )
                        .child(focusable_button_inset(
                            div()
                                .id("domain-chip-clear")
                                .size(px(metrics::ROW_ACTION_SIZE))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .cursor_pointer()
                                .aria_label("Clear domain filter")
                                .hover(move |s| s.bg(hover_bg))
                                .active(move |s| s.bg(press_bg))
                                .tooltip_text("Clear domain filter")
                                .on_click(|_, _, cx| {
                                    common::update_store(cx, false, |s, _| s.filters.domain = None)
                                })
                                .child(icon(IconName::X, metrics::ICON_SM, palette.text_secondary)),
                            palette,
                        )),
                ),
            SharedString::from(format!("domain-chip-in-{domain_label}")),
            motion::MENU_SLIDE_PX,
            motion::FAST_MS,
        ))
    }

    fn pill(
        id: impl Into<gpui_kit::ElementId>,
        label: SharedString,
        count: Option<usize>,
        pressed: bool,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut gpui_kit::App) + 'static,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let pressed_hover = palette.selection_hover;
        Self::pill_with_hover(id, label, count, pressed, pressed_hover, palette, on_click)
    }

    /// [`Self::pill`] with its own fill for hovering a pressed pill. An element takes one hover
    /// style (GPUI asserts on a second), so callers cannot add theirs afterwards.
    fn pill_with_hover(
        id: impl Into<gpui_kit::ElementId>,
        label: SharedString,
        count: Option<usize>,
        pressed: bool,
        pressed_hover: Color,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut gpui_kit::App) + 'static,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let sel_hover = pressed_hover.to_hsla();
        let hover_bg = palette.hover.to_hsla();
        let hover_text = palette.text.to_hsla();
        let press_bg = palette.selection.opacity(0.45).to_hsla();
        let count = count.filter(|&n| n > 0);
        let aria = match count {
            Some(n) => format!("{label} ({n})"),
            None => label.to_string(),
        };
        focusable_button_inset(
            div()
                .id(id)
                .flex_none()
                .h(px(metrics::CONTROL_SM))
                .px(px(space::MD))
                .flex()
                .items_center()
                .gap(px(space::XS))
                .rounded_full()
                .text_size(px(typography::BADGE))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .whitespace_nowrap()
                .aria_label(aria)
                .aria_toggled(if pressed {
                    Toggled::True
                } else {
                    Toggled::False
                })
                .when_else(
                    pressed,
                    |el| {
                        el.bg(palette.selection.to_hsla())
                            .text_color(palette.selection_text.to_hsla())
                            .hover(move |s| s.bg(sel_hover))
                            .active(move |s| s.bg(sel_hover))
                    },
                    |el| {
                        el.text_color(palette.text_secondary.to_hsla())
                            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
                            .active(move |s| s.bg(press_bg))
                    },
                )
                .on_click(move |_, _, cx| on_click(cx)),
            palette,
        )
        .child(label)
        .when_some(count, |el, n| {
            el.child(
                div()
                    .text_size(px(typography::FOOTER_CHIP))
                    .when_else(
                        pressed,
                        |d| d.opacity(0.78),
                        |d| d.text_color(palette.muted.to_hsla()),
                    )
                    .child(SharedString::from(n.to_string())),
            )
        })
    }

    fn render_quick_filters(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (quick, views, matching, inspector_hidden, inspector_position) = {
            let s = self.store.read(cx);
            (
                s.filters.quick.clone(),
                s.snapshot.saved_filters.clone(),
                matching_view_id(&s.snapshot.saved_filters, &s.filters),
                s.prefs.inspector_hidden,
                s.prefs.inspector_position,
            )
        };
        let counts = self.quick_filter_counts();
        let group = |children: Vec<gpui_kit::AnyElement>| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(px(space::XXS))
                .pl(px(space::SM))
                .ml(px(space::XS))
                .border_l_1()
                .border_color(palette.line.to_hsla())
                .children(children)
        };
        let set_quick = |f: fn(&mut QuickFilters)| {
            move |cx: &mut gpui_kit::App| {
                common::update_store(cx, false, |s, _| f(&mut s.filters.quick))
            }
        };

        let protocols: Vec<gpui_kit::AnyElement> = Protocol::ALL
            .into_iter()
            .map(|p| {
                Self::pill(
                    ("qf-protocol", p as usize),
                    p.label().into(),
                    counts.map(|c| c.protocol(p)),
                    quick.protocols.contains(&p),
                    palette,
                    move |cx| {
                        common::update_store(cx, false, |s, _| s.filters.quick.toggle_protocol(p))
                    },
                )
                .into_any_element()
            })
            .collect();
        let types: Vec<gpui_kit::AnyElement> = ContentType::ALL
            .into_iter()
            .map(|t| {
                Self::pill(
                    ("qf-type", t as usize),
                    t.label().into(),
                    counts.map(|c| c.content_type(t)),
                    quick.content_types.contains(&t),
                    palette,
                    move |cx| {
                        common::update_store(cx, false, |s, _| {
                            s.filters.quick.toggle_content_type(t)
                        })
                    },
                )
                .into_any_element()
            })
            .collect();
        let statuses: Vec<gpui_kit::AnyElement> = (1u8..=5)
            .map(|n| {
                Self::pill(
                    ("qf-status", n as usize),
                    format!("{n}xx").into(),
                    counts.map(|c| c.status(n)),
                    quick.statuses.contains(&n),
                    palette,
                    move |cx| {
                        common::update_store(cx, false, |s, _| s.filters.quick.toggle_status(n))
                    },
                )
                .into_any_element()
            })
            .collect();
        let tls_warn_hover = palette.q_warn.mix(Color::TRANSPARENT, 26.0);
        let tls = Self::pill_with_hover(
            "qf-tls",
            "TLS errors".into(),
            counts.map(QuickFilterCounts::tls_errors),
            quick.tls_errors_only,
            tls_warn_hover,
            palette,
            set_quick(|q| q.tls_errors_only = !q.tls_errors_only),
        )
        .tooltip_text("Show only requests with TLS handshake errors")
        .border_1()
        .when_else(
            quick.tls_errors_only,
            |el| {
                el.border_color(palette.q_warn.mix(Color::TRANSPARENT, 45.0).to_hsla())
                    .bg(palette.q_warn.mix(Color::TRANSPARENT, 18.0).to_hsla())
                    .text_color(palette.q_warn.to_hsla())
            },
            |el| el.border_color(Color::TRANSPARENT.to_hsla()),
        )
        .into_any_element();

        let scroll = self.quick_scroll.clone();
        let canvas_scroll = scroll.clone();
        let chevron_entity = cx.entity().downgrade();
        let canvas_entity = cx.entity().downgrade();
        let offset = f32::from(scroll.offset().x);
        let max = f32::from(scroll.max_offset().x);
        let can_left = offset < -1.;
        let can_right = offset > -(max - 1.) && max > 1.;
        let chevron_hover_bg = palette.hover.to_hsla();
        let chevron_press_bg = palette.selection.opacity(0.4).to_hsla();
        let chevron = |id: &'static str,
                       glyph: IconName,
                       enabled: bool,
                       direction: f32,
                       label: &'static str| {
            let scroll = scroll.clone();
            let entity = chevron_entity.clone();
            div()
                .id(id)
                .flex_none()
                .w(px(metrics::QUICK_FILTER_SCROLL_WIDTH))
                .h(px(metrics::CONTROL_SM))
                .rounded(px(radii::BUTTON))
                .flex()
                .items_center()
                .justify_center()
                .tooltip_text(label)
                .when(enabled, |el| {
                    focusable_button_inset(
                        el.cursor_pointer()
                            .aria_label(label)
                            .hover(move |s| s.bg(chevron_hover_bg))
                            .active(move |s| s.bg(chevron_press_bg))
                            .on_click(move |_, window, cx| {
                                let width = f32::from(scroll.bounds().size.width);
                                let target = quick_scroll_target(
                                    f32::from(scroll.offset().x),
                                    width,
                                    f32::from(scroll.max_offset().x),
                                    direction,
                                );
                                // Scroll offsets are screen pixels.
                                scroll.set_offset(point(fixed_px(target), scroll.offset().y));
                                window.refresh();
                                let _ = entity.update(cx, |_, cx| cx.notify());
                            }),
                        palette,
                    )
                })
                .child(icon(
                    glyph,
                    metrics::ICON_SM,
                    if enabled {
                        palette.text_secondary
                    } else {
                        palette.muted.opacity(alpha::DISABLED)
                    },
                ))
        };

        let has_matching_view = matching.is_some();
        let saved_label: SharedString = matching
            .as_ref()
            .and_then(|id| views.iter().find(|v| &v.id == id))
            .map(|v| v.name.clone())
            .unwrap_or_else(|| "Saved filters".into())
            .into();
        let saved_tooltip = if has_matching_view {
            format!("{saved_label} — apply or manage saved filters")
        } else {
            "Apply or manage saved filters".to_string()
        };
        let menu_views = views.clone();
        let saved = Button::new("saved-view-chooser")
            .label(saved_label)
            .ghost()
            .small()
            .dropdown_caret(true)
            .cursor_pointer()
            .h(px(metrics::CONTROL_SM))
            .rounded(px(radii::BUTTON))
            .max_w(px(metrics::SAVED_FILTER_MAX_WIDTH))
            .text_size(px(typography::BADGE))
            .tooltip(saved_tooltip)
            .when_else(
                has_matching_view,
                |b| {
                    b.text_color(palette.accent.to_hsla())
                        .font_weight(FontWeight::MEDIUM)
                },
                |b| b.text_color(palette.text_secondary.to_hsla()),
            )
            .dropdown_menu(move |mut menu, _, _| {
                for view in menu_views.iter() {
                    let view = view.clone();
                    let checked = matching.as_deref() == Some(view.id.as_str());
                    menu = menu.item(
                        PopupMenuItem::new(view.name.clone())
                            .checked(checked)
                            .on_click(move |_, _, cx| {
                                common::update_store(cx, true, |s, _| {
                                    apply_saved_view(&mut s.filters, &view)
                                });
                            }),
                    );
                }
                if !menu_views.is_empty() {
                    menu = menu.separator();
                }
                menu.item(
                    PopupMenuItem::new("Save or manage filters")
                        .on_click(|_, _, cx| common::open_tool(ToolId::SavedFilters, None, cx)),
                )
            });

        let all_hover = palette.accent.mix(Color::TRANSPARENT, 20.0);
        div()
            .relative()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_none()
            .items_center()
            .h(px(44.))
            .px(px(space::SM))
            .gap(px(space::XS))
            .border_b_1()
            .border_color(palette.line_subtle.to_hsla())
            .child(chevron(
                "qf-left",
                IconName::ChevronLeft,
                can_left,
                -1.,
                "Scroll quick filters left",
            ))
            .child(
                // The viewport is wrapped so a soft edge fade can hide a chip that is only
                // partially scrolled into view (the half-clipped `O` next to the chevron).
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .id("quick-filter-viewport")
                            .flex()
                            .items_center()
                            .gap(px(space::XXS))
                            .w_full()
                            .min_w_0()
                            .overflow_x_scroll()
                            .track_scroll(&self.quick_scroll)
                            // `All` is an outlined accent ring with a faint fill, not a solid selection pill.
                            .child(
                                Self::pill_with_hover(
                                    "qf-all",
                                    "All".into(),
                                    None,
                                    quick_all_pressed(&quick),
                                    all_hover,
                                    palette,
                                    |cx| {
                                        common::update_store(cx, false, |s, _| {
                                            s.filters.quick = QuickFilters::default()
                                        })
                                    },
                                )
                                .tooltip_text("Show all requests (reset quick filters)")
                                .border_1()
                                .when_else(
                                    quick_all_pressed(&quick),
                                    |el| {
                                        el.border_color(palette.accent.to_hsla())
                                            .bg(palette
                                                .accent
                                                .mix(Color::TRANSPARENT, 12.0)
                                                .to_hsla())
                                            .text_color(palette.accent.to_hsla())
                                    },
                                    |el| el.border_color(Color::TRANSPARENT.to_hsla()),
                                ),
                            )
                            .child(group(protocols))
                            .child(group(types))
                            .child(group(statuses))
                            .child(group(vec![tls])),
                    )
                    // Fades paint after (above) the scrolling viewport.
                    .when(can_left, |el| el.child(edge_fade(palette, true)))
                    .when(can_right, |el| el.child(edge_fade(palette, false))),
            )
            .child(chevron(
                "qf-right",
                IconName::ChevronRight,
                can_right,
                1.,
                "Scroll quick filters right",
            ))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(space::XS))
                    .min_w(px(metrics::FILTER_END_MIN_WIDTH))
                    .max_w(px(metrics::FILTER_END_MAX_WIDTH + 80.))
                    .child(saved)
                    .child({
                        let glass_active = glass::is_active(cx);
                        let columns_fg = if glass_active {
                            palette.text
                        } else {
                            palette.text_secondary
                        };
                        let dark = ActiveStreamglassTheme::mode(cx).is_dark();
                        let hover_bg = if glass_active {
                            palette
                                .text
                                .opacity(if dark { 0.09 } else { 0.07 })
                                .to_hsla()
                        } else {
                            palette.hover.to_hsla()
                        };
                        let active_bg = if glass_active {
                            palette
                                .text
                                .opacity(if dark { 0.16 } else { 0.13 })
                                .to_hsla()
                        } else {
                            palette.selection.opacity(0.6).to_hsla()
                        };
                        let columns_bounds = self.columns_bounds.clone();
                        let columns_click_bounds = self.columns_bounds.clone();
                        let tools_group = div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(space::XXS))
                            .p(px(space::XXS))
                            .rounded_full()
                            .child(
                                focusable_button(
                                    div()
                                        .id("columns-button")
                                        .relative()
                                        .flex()
                                        .flex_none()
                                        .items_center()
                                        .justify_center()
                                        .h(px(metrics::CONTROL_SM))
                                        .min_w(px(metrics::CONTROL_SM))
                                        .px(px(space::SM))
                                        .rounded_full()
                                        .cursor_pointer()
                                        .aria_label("Choose table columns")
                                        .text_color(columns_fg.to_hsla())
                                        .when(self.hover.is_hovered("columns"), |el| {
                                            el.bg(hover_bg)
                                        })
                                        .hover(move |s| s.bg(hover_bg))
                                        .active(move |s| s.bg(active_bg))
                                        .tooltip_text("Choose table columns")
                                        .on_hover(cx.listener(
                                            |this, hovered: &bool, window, cx| {
                                                // Pointer position feeds the stationary-cursor reflow guard.
                                                crate::components::apply_hover(
                                                    this,
                                                    cx,
                                                    |this: &mut FilterBar| &mut this.hover,
                                                    "columns",
                                                    *hovered,
                                                    Some(window.mouse_position()),
                                                );
                                            },
                                        ))
                                        .on_click(move |_, _, cx| {
                                            match columns_click_bounds.get() {
                                                Some(bounds) => {
                                                    super::traffic_table::open_column_menu_at(
                                                        bounds, cx,
                                                    );
                                                }
                                                None => {
                                                    super::traffic_table::open_column_menu(
                                                        None, cx,
                                                    );
                                                }
                                            }
                                        }),
                                    palette,
                                )
                                .child(icon(IconName::Columns3, metrics::ICON_MD, columns_fg))
                                .children(self.hover.render_label(
                                    "columns",
                                    "Columns",
                                    space::SM,
                                    typography::BADGE,
                                    FontWeight::MEDIUM,
                                ))
                                .child(
                                    gpui_kit::canvas(
                                        move |bounds, _, _| {
                                            columns_bounds.set(Some(bounds));
                                        },
                                        |_, _, _, _| {},
                                    )
                                    .absolute()
                                    .inset_0(),
                                ),
                            )
                            .when(inspector_hidden, |el| {
                                el.child(
                                    focusable_button(
                                        div()
                                            .id("show-inspector")
                                            .size(px(metrics::CONTROL_SM))
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .justify_center()
                                            .rounded_full()
                                            .cursor_pointer()
                                            .aria_label("Show inspector")
                                            .hover(move |s| s.bg(hover_bg))
                                            .active(move |s| s.bg(active_bg))
                                            .tooltip_text("Show inspector")
                                            .on_click(|_, _, cx| {
                                                common::update_store(cx, true, |s, _| {
                                                    s.set_inspector_hidden(false)
                                                })
                                            }),
                                        palette,
                                    )
                                    .child(icon(
                                        if inspector_position == InspectorPosition::Below {
                                            IconName::PanelBottom
                                        } else {
                                            IconName::PanelRight
                                        },
                                        metrics::ICON_MD,
                                        columns_fg,
                                    )),
                                )
                            });
                        glass_capsule(
                            "fb-cap-tools",
                            GlassSpec::chrome_pill("fb", palette.raised, Some(palette.line)),
                            tools_group,
                        )
                    }),
            )
            .child(
                gpui_kit::canvas(
                    move |_, _, cx| {
                        let max_x = f32::from(canvas_scroll.max_offset().x);
                        let _ = canvas_entity.update(cx, |this, cx| {
                            if (max_x - this.last_quick_max_x).abs() > 0.5 {
                                this.last_quick_max_x = max_x;
                                cx.notify();
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
    }

    fn scope_button(
        id: SharedString,
        scope: SearchScope,
        accent: bool,
        on_pick: impl Fn(SearchScope, &mut gpui_kit::App) + 'static,
        palette: &StreamglassPalette,
    ) -> impl IntoElement {
        let on_pick = std::rc::Rc::new(on_pick);
        Button::new(id)
            .label(scope.label())
            .ghost()
            .small()
            .dropdown_caret(true)
            .cursor_pointer()
            .h(px(metrics::FILTER_CONTROL_HEIGHT))
            .when(accent, |b| {
                b.text_color(palette.accent.to_hsla())
                    .font_weight(FontWeight::SEMIBOLD)
            })
            .tooltip("Search content")
            .dropdown_menu(move |mut menu, _, _| {
                for option in SearchScope::ALL {
                    let on_pick = on_pick.clone();
                    menu = menu.item(
                        PopupMenuItem::new(option.label())
                            .checked(option == scope)
                            .on_click(move |_, _, cx| on_pick(option, cx)),
                    );
                }
                menu
            })
    }

    fn mode_button(
        id: SharedString,
        mode: MatchMode,
        on_pick: impl Fn(MatchMode, &mut gpui_kit::App) + 'static,
    ) -> impl IntoElement {
        let on_pick = std::rc::Rc::new(on_pick);
        Button::new(id)
            .label(mode.label())
            .ghost()
            .small()
            .dropdown_caret(true)
            .cursor_pointer()
            .h(px(metrics::FILTER_CONTROL_HEIGHT))
            .tooltip("Match mode")
            .dropdown_menu(move |mut menu, _, _| {
                for option in MatchMode::ALL {
                    let on_pick = on_pick.clone();
                    menu = menu.item(
                        PopupMenuItem::new(option.label())
                            .checked(option == mode)
                            .on_click(move |_, _, cx| on_pick(option, cx)),
                    );
                }
                menu
            })
    }

    #[allow(clippy::too_many_arguments)]
    fn text_field(
        &self,
        input: &Entity<InputState>,
        searching: bool,
        focused: bool,
        has_error: bool,
        show_clear: bool,
        on_clear: impl Fn(&mut Window, &mut gpui_kit::App) + 'static,
        clear_id: SharedString,
        palette: &StreamglassPalette,
    ) -> impl IntoElement {
        let border_color = if has_error {
            palette.danger
        } else if focused {
            palette.accent
        } else {
            palette.line
        };
        let hover_border = palette.line_strong.to_hsla();
        let hover_bg = palette.hover.to_hsla();
        let press_bg = palette.selection.opacity(0.45).to_hsla();
        div()
            .flex_1()
            .min_w(px(140.))
            .h(px(metrics::FILTER_CONTROL_HEIGHT))
            .flex()
            .items_center()
            .gap(px(space::SM))
            .px(px(space::MD))
            .rounded(px(radii::FILTER_CONDITION))
            .border_1()
            .border_color(border_color.to_hsla())
            .when(!focused && !has_error, |el| {
                el.hover(move |s| s.border_color(hover_border))
            })
            .bg(palette.input.to_hsla())
            .child(if searching {
                Spinner::new()
                    .icon(Icon::new(IconName::LoaderCircle))
                    .color(palette.accent.to_hsla())
                    .with_size(px(13.))
                    .into_any_element()
            } else {
                icon(
                    IconName::Search,
                    13.,
                    if has_error {
                        palette.danger
                    } else if focused {
                        palette.accent
                    } else {
                        palette.muted
                    },
                )
                .into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(input).appearance(false).small()),
            )
            .when(show_clear, |el| {
                el.child(
                    focusable_button(
                        div()
                            .id(clear_id)
                            .size(px(metrics::CONTROL_SM))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BUTTON))
                            .cursor_pointer()
                            .aria_label("Clear filter text")
                            .hover(move |s| s.bg(hover_bg))
                            .active(move |s| s.bg(press_bg))
                            .tooltip_text("Clear")
                            .on_click(move |_, window, cx| on_clear(window, cx)),
                        palette,
                    )
                    .child(icon(
                        IconName::X,
                        metrics::ICON_SM,
                        palette.text_secondary,
                    )),
                )
            })
    }

    fn icon_button(
        id: &'static str,
        glyph: IconName,
        label: &'static str,
        enabled: bool,
        palette: &StreamglassPalette,
        on_click: impl Fn(&mut Window, &mut gpui_kit::App) + 'static,
    ) -> impl IntoElement {
        let hover_bg = palette.hover.to_hsla();
        let press_bg = palette.selection.opacity(0.45).to_hsla();
        div()
            .id(id)
            .size(px(metrics::FILTER_CONTROL_HEIGHT))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .rounded(px(radii::BUTTON))
            .tooltip_text(label)
            .when(enabled, |el| {
                focusable_button(
                    el.cursor_pointer()
                        .aria_label(label)
                        .hover(move |s| s.bg(hover_bg))
                        .active(move |s| s.bg(press_bg))
                        .on_click(move |_, window, cx| on_click(window, cx)),
                    palette,
                )
            })
            .child(icon(
                glyph,
                metrics::ICON_MD,
                if enabled {
                    palette.text_secondary
                } else {
                    palette.muted.opacity(alpha::DISABLED)
                },
            ))
    }

    fn render_bar(
        &self,
        palette: &StreamglassPalette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let (search, active) = {
            let s = self.store.read(cx);
            (s.filters.search.clone(), search_filter_active(s))
        };
        let entity = cx.entity().downgrade();
        let tint = palette.filter_active_fill();
        let has_error = search.error.is_some();
        let query_focused = self.query.focus_handle(cx).is_focused(window);
        let accent_bar = || {
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(3.))
                .bg(if has_error {
                    palette.danger.to_hsla()
                } else {
                    palette.accent.to_hsla()
                })
        };

        let main_row = {
            let query = self.query.clone();
            div()
                .relative()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(space::SM))
                .min_h(px(40.))
                .py(px(space::SM))
                .px(px(space::LG))
                .when(active, |el| el.bg(tint.to_hsla()).child(accent_bar()))
                .child(Self::scope_button(
                    "filter-scope".into(),
                    search.scope,
                    true,
                    |scope, cx| {
                        common::update_store(cx, false, |s, _| s.filters.search.scope = scope);
                    },
                    palette,
                ))
                .child(Self::mode_button(
                    "filter-mode".into(),
                    search.mode,
                    |mode, cx| {
                        common::update_store(cx, false, |s, _| s.filters.search.mode = mode);
                    },
                ))
                .child(self.text_field(
                    &self.query,
                    search.show_searching_indicator(),
                    query_focused,
                    has_error,
                    !search.text.is_empty(),
                    move |window, cx| {
                        query.update(cx, |i, cx| {
                            i.set_value(String::new(), window, cx);
                            i.focus(window, cx);
                        });
                        common::update_store(cx, false, |s, _| {
                            s.filters.search.text.clear();
                        });
                    },
                    "filter-clear".into(),
                    palette,
                ))
                .child(Self::icon_button(
                    "filter-add",
                    IconName::Plus,
                    "Add a condition",
                    search.can_add_condition(),
                    palette,
                    {
                        let entity = entity.clone();
                        move |window, cx| {
                            entity
                                .update(cx, |this, cx| this.add_condition(window, cx))
                                .ok();
                        }
                    },
                ))
                .child(Self::icon_button(
                    "filter-close",
                    IconName::X,
                    "Clear and close (Esc)",
                    true,
                    palette,
                    |_, cx| common::update_store(cx, false, |s, _| close_filter(s)),
                ))
        };

        let cond_hover_bg = palette.hover.to_hsla();
        let cond_press_bg = palette.selection.opacity(0.45).to_hsla();
        let extra_rows: Vec<_> = search.conditions.iter().enumerate().filter_map(|(index, condition)| {
            let input = self.conditions.get(index)?.clone();
            let clear_input = input.clone();
            let cond_focused = input.focus_handle(cx).is_focused(window);
            let entity = entity.clone();
            let joiner = condition.joiner;
            Some(fade_slide_down(
                div()
                    .relative()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(space::SM))
                    .min_h(px(36.))
                    .py(px(space::XS))
                    .px(px(space::LG))
                    .bg(tint.to_hsla())
                    .child(accent_bar())
                    .child(
                        Button::new(SharedString::from(format!("cond-joiner-{index}")))
                            .label(joiner.as_api().to_uppercase())
                            .ghost()
                            .small()
                            .dropdown_caret(true)
                            .cursor_pointer()
                            .h(px(metrics::FILTER_CONTROL_HEIGHT))
                            .w(px(64.))
                            .text_color(palette.accent.to_hsla())
                            .font_weight(FontWeight::SEMIBOLD)
                            .tooltip("Combine with previous condition (AND / OR)")
                            .dropdown_menu(move |menu, _, _| {
                                let pick = |j: Joiner| {
                                    move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| {
                                        common::update_store(cx, false, |s, _| {
                                            if let Some(c) = s.filters.search.conditions.get_mut(index) {
                                                c.joiner = j;
                                            }
                                        })
                                    }
                                };
                                menu.item(PopupMenuItem::new("AND").checked(joiner == Joiner::And).on_click(pick(Joiner::And)))
                                    .item(PopupMenuItem::new("OR").checked(joiner == Joiner::Or).on_click(pick(Joiner::Or)))
                            }),
                    )
                    .child(Self::scope_button(format!("cond-scope-{index}").into(), condition.scope, false, move |scope, cx| {
                        common::update_store(cx, false, |s, _| {
                            if let Some(c) = s.filters.search.conditions.get_mut(index) {
                                c.scope = scope;
                            }
                        })
                    }, palette))
                    .child(Self::mode_button(format!("cond-mode-{index}").into(), condition.mode, move |mode, cx| {
                        common::update_store(cx, false, |s, _| {
                            if let Some(c) = s.filters.search.conditions.get_mut(index) {
                                c.mode = mode;
                            }
                        })
                    }))
                    .child(self.text_field(
                        &input,
                        false,
                        cond_focused,
                        false,
                        !condition.text.is_empty(),
                        move |window, cx| {
                            clear_input.update(cx, |i, cx| {
                                i.set_value(String::new(), window, cx);
                                i.focus(window, cx);
                            });
                            common::update_store(cx, false, |s, _| {
                                if let Some(c) = s.filters.search.conditions.get_mut(index) {
                                    c.text.clear();
                                }
                            });
                        },
                        format!("cond-clear-{index}").into(),
                        palette,
                    ))
                    .child(
                        focusable_button(
                            div()
                                .id(("cond-remove", index))
                                .size(px(metrics::FILTER_CONTROL_HEIGHT))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(px(radii::BUTTON))
                                .cursor_pointer()
                                .aria_label("Remove condition")
                                .hover(move |s| s.bg(cond_hover_bg))
                                .active(move |s| s.bg(cond_press_bg))
                                .tooltip_text("Remove condition")
                                .on_click(move |_, window, cx| {
                                    entity
                                        .update(cx, |this, cx| this.remove_condition(index, window, cx))
                                        .ok();
                                }),
                            palette,
                        )
                        .child(icon(IconName::X, metrics::ICON_MD, palette.text_secondary)),
                    ),
                ("cond-row", index),
                motion::MENU_SLIDE_PX,
                motion::FAST_MS,
            ))
        })
        .collect();

        div()
            .id("filter-bar")
            .key_context(contexts::FILTER_BAR)
            .on_action(cx.listener(|this, _: &DismissFilter, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &AddFilterCondition, window, cx| {
                this.add_condition(window, cx)
            }))
            .flex()
            .flex_col()
            .flex_none()
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .child(main_row)
            .children(extra_rows)
    }

    fn render_summary(
        &self,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let s = self.store.read(cx);
        let error = s.filters.search.error.clone();
        let has_filters = s.has_active_filters();
        if !has_filters && error.is_none() {
            return None;
        }
        let shown = s.displayed_filtered_count();
        let total = s.snapshot.records.len();
        let parts = s.filter_summary_parts();
        let suffix: String = parts.iter().map(|p| format!(" · {p}")).collect();
        let shown_label = shown.map_or_else(|| "—".to_string(), |count| count.to_string());
        let full_summary = format!("Showing {shown_label} of {total}{suffix}");
        let clear_hover = palette.accent.mix(Color::TRANSPARENT, 14.0).to_hsla();
        let clear_active = palette.accent.mix(Color::TRANSPARENT, 22.0).to_hsla();
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .when(has_filters, |el| {
                    el.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .min_h(px(26.))
                            .px(px(space::LG))
                            .bg(palette.panel.opacity(0.6).to_hsla())
                            .border_b_1()
                            .border_color(palette.line_subtle.to_hsla())
                            .text_size(px(typography::BADGE))
                            .text_color(palette.muted.to_hsla())
                            .child(
                                div()
                                    .id("filter-summary-text")
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .flex()
                                    .gap(px(space::XS))
                                    .tooltip_text(full_summary)
                                    .child(SharedString::from("Showing"))
                                    .child(match shown {
                                        Some(count) => div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(palette.text.to_hsla())
                                            .child(SharedString::from(count.to_string())),
                                        None => div()
                                            .text_color(palette.muted.to_hsla())
                                            .child(SharedString::from("—")),
                                    })
                                    .child(SharedString::from(format!("of {total}{suffix}"))),
                            )
                            .child(
                                focusable_button_inset(
                                    div()
                                        .id("clear-all-filters")
                                        .flex_none()
                                        .px(px(space::SM))
                                        .py(px(space::XXS))
                                        .rounded(px(radii::BADGE))
                                        .cursor_pointer()
                                        .aria_label("Clear all filters")
                                        .text_color(palette.accent.to_hsla())
                                        .font_weight(FontWeight::MEDIUM)
                                        .hover(move |s| s.bg(clear_hover))
                                        .active(move |s| s.bg(clear_active))
                                        .tooltip_text("Reset all active filters")
                                        .on_click(|_, _, cx| {
                                            common::update_store(cx, true, |s, _| {
                                                s.clear_all_filters()
                                            })
                                        }),
                                    palette,
                                )
                                .child(SharedString::from("Clear all")),
                            ),
                    )
                })
                .when_some(error, |el, error| {
                    el.child(
                        div()
                            .id("search-error")
                            .flex()
                            .items_center()
                            .gap(px(space::SM))
                            .px(px(space::LG))
                            .py(px(space::XS))
                            .border_b_1()
                            .border_color(palette.danger.mix(palette.line, 25.0).to_hsla())
                            .text_size(px(typography::BADGE))
                            .text_color(palette.danger.to_hsla())
                            .bg(palette.danger.mix(Color::TRANSPARENT, 10.0).to_hsla())
                            .child(icon(IconName::CircleAlert, 12., palette.danger))
                            .child(div().flex_1().min_w_0().child(SharedString::from(error))),
                    )
                }),
        )
    }
}

/// 16px horizontal fade into the pane background over the quick-filter viewport edge.
fn edge_fade(palette: &StreamglassPalette, left: bool) -> gpui_kit::Div {
    let clear = palette.bg.opacity(0.0).to_hsla();
    let solid = palette.bg.to_hsla();
    let (from, to) = if left { (solid, clear) } else { (clear, solid) };
    let edge = div()
        .absolute()
        .top_0()
        .bottom_0()
        .w(px(space::XL))
        .bg(linear_gradient(
            90.0,
            linear_color_stop(from, 0.0),
            linear_color_stop(to, 1.0),
        ));
    if left { edge.left_0() } else { edge.right_0() }
}

impl Render for FilterBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        let show_bar = {
            let s = self.store.read(cx);
            s.filters.search.open || search_filter_active(s)
        };
        // Keep the column-menu overlay flag honest when its trigger re-renders.
        let _ = matches!(self.store.read(cx).overlay, ActiveOverlay::ColumnMenu);
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_none()
            .w_full()
            .on_mouse_down(MouseButton::Left, |_, _, _| {})
            .child(glass_scope_begin("fb"))
            .children(self.render_domain_chip(&palette, cx))
            .child(self.render_quick_filters(&palette, cx))
            // Smooth reveal (reduced-motion safe) when the ⌘F bar opens.
            .when(show_bar, |el| {
                el.child(fade_slide_down(
                    self.render_bar(&palette, window, cx),
                    "filter-bar-reveal",
                    motion::MENU_SLIDE_PX,
                    motion::MENU_IN_MS,
                ))
            })
            .children(self.render_summary(&palette, cx))
            .child(crate::overlays::walkthrough::walkthrough_target(
                crate::overlays::walkthrough::targets::FILTERS,
            ))
            .child(glass_scope_sweep("fb"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use streamglass_core::SearchCondition;

    fn view(id: &str) -> SavedFilter {
        SavedFilter {
            id: id.into(),
            name: format!("View {id}"),
            filter: "token".into(),
            scope: "request".into(),
            mode: "not_contains".into(),
            protocols: vec!["HTTPS".into(), "SSE".into()],
            statuses: vec![5, 4],
            device: "all".into(),
            application: None,
            library: "sse".into(),
            conditions: Some(vec![SearchCondition {
                joiner: "or".into(),
                scope: "event".into(),
                mode: "wildcard".into(),
                filter: "ping*".into(),
            }]),
            content_types: Some(vec!["json".into()]),
        }
    }

    #[test]
    fn api_parsers_round_trip_and_default() {
        for scope in SearchScope::ALL {
            assert_eq!(scope_from_api(scope.as_api()), scope);
        }
        for mode in MatchMode::ALL {
            assert_eq!(mode_from_api(mode.as_api()), mode);
        }
        assert_eq!(scope_from_api("bogus"), SearchScope::Url);
        assert_eq!(joiner_from_api("OR"), Joiner::Or);
        assert_eq!(joiner_from_api(""), Joiner::And);
        assert_eq!(
            library_from_api(library_as_api(Library::Pinned)),
            Library::Pinned
        );
        assert_eq!(protocol_from_label("https"), Some(Protocol::Https));
    }

    #[test]
    fn query_is_capped_at_1024_chars() {
        let long = "é".repeat(2000);
        assert_eq!(clamp_query(&long).chars().count(), MAX_QUERY_CHARS);
        assert_eq!(clamp_query("abc"), "abc");
    }

    #[test]
    fn applying_a_saved_view_sets_every_filter_and_then_matches() {
        let mut filters = TrafficFilters::default();
        filters.domain = Some(crate::state::DomainFilter {
            host: "api.example.test".into(),
            path: None,
        });
        let v = view("v1");
        apply_saved_view(&mut filters, &v);
        assert_eq!(filters.applied_view_id.as_deref(), Some("v1"));
        assert_eq!(filters.search.text, "token");
        assert_eq!(filters.search.scope, SearchScope::Request);
        assert_eq!(filters.search.mode, MatchMode::NotContains);
        assert_eq!(filters.search.conditions.len(), 1);
        assert_eq!(filters.search.conditions[0].joiner, Joiner::Or);
        assert_eq!(
            filters.quick.protocols,
            vec![Protocol::Https, Protocol::Sse]
        );
        assert_eq!(filters.quick.content_types, vec![ContentType::Json]);
        assert_eq!(filters.library, Library::Sse);
        assert!(filters.device.is_none());
        assert!(
            filters.domain.is_some(),
            "domain is not part of a saved view"
        );
        assert!(view_matches(&v, &filters));
        assert_eq!(
            matching_view_id(&[view("other"), v.clone()], &filters).as_deref(),
            Some("v1"),
            "the applied view wins while it still matches"
        );
        filters.search.text = "changed".into();
        assert!(!view_matches(&v, &filters));
        assert_eq!(matching_view_id(&[v], &filters), None);
    }

    #[test]
    fn applied_view_wins_among_identical_views() {
        let mut filters = TrafficFilters::default();
        let (a, b) = (view("a"), view("b"));
        apply_saved_view(&mut filters, &b);
        assert_eq!(matching_view_id(&[a, b], &filters).as_deref(), Some("b"));
    }

    #[test]
    fn extra_conditions_are_capped_at_seven() {
        let mut v = view("v");
        v.conditions = Some(
            (0..12)
                .map(|i| SearchCondition {
                    joiner: "and".into(),
                    scope: "url".into(),
                    mode: "contains".into(),
                    filter: format!("x{i}"),
                })
                .collect(),
        );
        assert_eq!(conditions_from_view(&v).len(), MAX_EXTRA_CONDITIONS);
        let mut search = crate::state::SearchState::default();
        for _ in 0..MAX_EXTRA_CONDITIONS {
            assert!(search.add_condition());
        }
        assert!(!search.can_add_condition() && !search.add_condition());
    }

    #[test]
    fn quick_scroll_steps_and_clamps() {
        assert_eq!(quick_scroll_target(0., 400., 600., 1.), -260.);
        assert_eq!(quick_scroll_target(0., 100., 600., 1.), -160.);
        assert_eq!(quick_scroll_target(-500., 400., 600., 1.), -600.);
        assert_eq!(quick_scroll_target(-100., 400., 600., -1.), 0.);
        assert!(quick_all_pressed(&QuickFilters::default()));
        assert_eq!(summary_prefix(3, 9), "Showing 3 of 9");
    }

    #[test]
    fn quick_filter_counts_match_row_predicates_and_non_quick_scope() {
        use crate::bridge::{shared_rows, synthetic_row};
        use streamglass_core::TlsFailureInfo;

        let mut http_form = synthetic_row("r1", "POST", "http://api.example.test/login", 1.0);
        http_form.status_code = Some(201);
        http_form.request_content_type = "application/x-www-form-urlencoded".into();
        http_form.response_content_type = "application/json".into();

        let mut https_sse = synthetic_row("r2", "GET", "https://stream.example.test/events", 2.0);
        https_sse.status_code = Some(503);
        https_sse.is_sse = true;
        https_sse.response_content_type = "text/event-stream".into();
        https_sse.has_json_events = true;

        let mut tunnel_err = synthetic_row("r3", "CONNECT", "pinned.example.test:443", 3.0);
        tunnel_err.kind = "tunnel".into();
        tunnel_err.status_code = Some(200);
        tunnel_err.device = "10.0.0.5".into();
        tunnel_err.tls_failure = Some(TlsFailureInfo {
            side: "client".into(),
            reason: "unknown ca".into(),
            at: 3.0,
            likely_cause: "pinning".into(),
        });

        let counts = compute_quick_filter_counts([&http_form, &https_sse, &tunnel_err]);
        assert_eq!(counts.protocol(Protocol::Http), 1);
        assert_eq!(counts.protocol(Protocol::Https), 2);
        assert_eq!(counts.protocol(Protocol::Sse), 1);
        assert_eq!(counts.content_type(ContentType::Json), 2);
        assert_eq!(counts.content_type(ContentType::Form), 1);
        assert_eq!(counts.status(2), 1);
        assert_eq!(counts.status(5), 1);
        assert_eq!(counts.status(4), 0);
        assert_eq!(counts.tls_errors(), 1);

        let mut store = AppStore::default();
        let mut snap = store.snapshot.clone();
        snap.records = shared_rows([http_form, https_sse, tunnel_err]);
        store.apply_snapshot(snap);

        // Quick-filter toggles do not alter pill counts.
        store.filters.quick.toggle_status(5);
        let full = compute_quick_filter_counts_for_store(&store);
        assert_eq!(full, counts);

        // Non-quick filters (e.g. device) scope the pill counts.
        store.filters.device = Some("10.0.0.5".into());
        let scoped = compute_quick_filter_counts_for_store(&store);
        assert_eq!(scoped.protocol(Protocol::Https), 1);
        assert_eq!(scoped.protocol(Protocol::Http), 0);
        assert_eq!(scoped.tls_errors(), 1);
    }

    #[test]
    fn quick_filter_counts_stay_stable_while_initial_search_pending() {
        use crate::bridge::{shared_rows, synthetic_row};

        let mut store = AppStore::default();
        let mut snap = store.snapshot.clone();
        snap.records = shared_rows([
            synthetic_row("r1", "GET", "https://api.example.com/v1", 1.0),
            synthetic_row("r2", "POST", "http://api.example.com/v2", 2.0),
        ]);
        store.apply_snapshot(snap);

        // Entering a first query before matching_ids lands must not flash pill counts to 0.
        store.filters.search.text = "v1".into();
        let pending = compute_quick_filter_counts_for_store(&store);
        assert_eq!(pending.protocol(Protocol::Https), 1);
        assert_eq!(pending.protocol(Protocol::Http), 1);

        // Once the search settles, pill counts reflect matching_ids.
        let req = store.filters.search.request();
        store.filters.search.apply_result(
            req,
            Ok(crate::bridge::SearchResponse {
                ids: vec!["r1".into()],
                warning: None,
            }),
        );
        let settled = compute_quick_filter_counts_for_store(&store);
        assert_eq!(settled.protocol(Protocol::Https), 1);
        assert_eq!(settled.protocol(Protocol::Http), 0);
    }

    #[test]
    fn search_schedule_never_shows_indicator_on_background_traffic() {
        let mut search = crate::state::SearchState {
            open: true,
            text: "nomatch".into(),
            ..Default::default()
        };
        let mut schedule = SearchScheduleState::new(1);

        // Initial user query: indicator delayed, not shown immediately.
        let (start, changed) = schedule.begin(&mut search, 1);
        let start = start.expect("active query starts search");
        assert!(!changed);
        assert!(start.show_indicator_after_delay);
        assert!(!search.searching);

        // Fast completion before delay elapses: never shows "Searching…".
        let done = schedule.complete(
            start.generation,
            start.request.clone(),
            Ok(crate::bridge::SearchResponse {
                ids: Vec::new(),
                warning: None,
            }),
            &mut search,
        );
        assert!(done.store_changed);
        assert!(!done.needs_background_rerun);
        assert!(search.is_settled_for_current());
        assert!(!search.searching);
        // A late delay callback for that generation is ignored.
        assert!(!schedule.on_indicator_delay_elapsed(start.generation, &mut search));
        assert!(!search.searching);

        // New background traffic arrives (revision 1 -> 2, same query).
        let req = search.request();
        assert!(schedule.needs_schedule(2, true, &req));
        let (bg_start, bg_changed) = schedule.begin(&mut search, 2);
        let bg_start = bg_start.expect("background re-eval runs");
        assert!(!bg_changed);
        assert!(
            !bg_start.show_indicator_after_delay,
            "background refresh must not arm the searching indicator"
        );
        assert!(!search.searching);
        assert!(!schedule.on_indicator_delay_elapsed(bg_start.generation, &mut search));
        assert!(!search.show_searching_indicator());

        // Background re-eval with still-empty result changes nothing (no redraw).
        let bg_done = schedule.complete(
            bg_start.generation,
            bg_start.request,
            Ok(crate::bridge::SearchResponse {
                ids: Vec::new(),
                warning: None,
            }),
            &mut search,
        );
        assert!(!bg_done.store_changed);
        assert!(!search.searching);

        // Background re-eval when a matching request finally arrives updates results cleanly.
        assert!(schedule.needs_schedule(3, true, &req));
        let (match_start, _) = schedule.begin(&mut search, 3);
        let match_start = match_start.unwrap();
        assert!(!match_start.show_indicator_after_delay);
        let match_done = schedule.complete(
            match_start.generation,
            match_start.request,
            Ok(crate::bridge::SearchResponse {
                ids: vec!["r3".into()],
                warning: None,
            }),
            &mut search,
        );
        assert!(match_done.store_changed);
        assert_eq!(search.matching_ids, Some(HashSet::from(["r3".to_string()])));
    }

    #[test]
    fn search_schedule_shows_indicator_only_after_delay_on_user_query_change() {
        let mut search = crate::state::SearchState {
            open: true,
            text: "first".into(),
            ..Default::default()
        };
        let mut schedule = SearchScheduleState::new(1);

        // Settle "first" with 0 matches.
        let (s1, _) = schedule.begin(&mut search, 1);
        let s1 = s1.unwrap();
        schedule.complete(
            s1.generation,
            s1.request,
            Ok(crate::bridge::SearchResponse {
                ids: Vec::new(),
                warning: None,
            }),
            &mut search,
        );

        // User changes query to "second": not immediately searching, delay armed.
        search.text = "second".into();
        let (s2, changed) = schedule.begin(&mut search, 1);
        let s2 = s2.unwrap();
        assert!(!changed);
        assert!(s2.show_indicator_after_delay);
        assert!(!search.searching);
        assert!(!search.show_searching_indicator());

        // Indicator delay elapses while "second" is still running.
        assert!(schedule.on_indicator_delay_elapsed(s2.generation, &mut search));
        assert!(search.searching);
        assert!(search.show_searching_indicator());

        // User edits to "third" before "second" returns: clears indicator & bumps generation.
        search.text = "third".into();
        let (s3, changed) = schedule.begin(&mut search, 1);
        let s3 = s3.unwrap();
        assert!(changed);
        assert!(!search.searching);
        assert!(!schedule.on_indicator_delay_elapsed(s2.generation, &mut search));

        // Stale response for "second" is ignored.
        let stale = schedule.complete(
            s2.generation,
            s2.request,
            Ok(crate::bridge::SearchResponse {
                ids: vec!["stale".into()],
                warning: None,
            }),
            &mut search,
        );
        assert!(!stale.store_changed);
        assert_eq!(search.matching_ids, Some(HashSet::new()));

        // Fast response for "third" settles without ever showing the indicator.
        let done = schedule.complete(
            s3.generation,
            s3.request.clone(),
            Ok(crate::bridge::SearchResponse {
                ids: vec!["r9".into()],
                warning: None,
            }),
            &mut search,
        );
        assert!(done.store_changed);
        assert!(!search.searching);
        assert_eq!(search.settled_request, Some(s3.request));
    }

    #[test]
    fn search_schedule_reruns_silently_when_traffic_arrives_mid_search() {
        let mut search = crate::state::SearchState {
            open: true,
            text: "needle".into(),
            ..Default::default()
        };
        let mut schedule = SearchScheduleState::new(1);
        let (s1, _) = schedule.begin(&mut search, 1);
        let s1 = s1.unwrap();

        // Traffic rev 2 arrives while rev 1 search is still running: does not restart mid-flight.
        assert!(!schedule.needs_schedule(2, true, &s1.request));

        // When rev 1 completes, schedule requests one silent background re-run for rev 2.
        let done = schedule.complete(
            s1.generation,
            s1.request,
            Ok(crate::bridge::SearchResponse {
                ids: Vec::new(),
                warning: None,
            }),
            &mut search,
        );
        assert!(done.needs_background_rerun);
        let (s2, _) = schedule.begin(&mut search, 2);
        let s2 = s2.unwrap();
        assert!(!s2.show_indicator_after_delay);
    }
}
