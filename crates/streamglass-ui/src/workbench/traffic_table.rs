//! Virtualized traffic table (spec §3.A "Traffic pane" 5-7, `App.tsx:123,144,390,424,532-544`,
//! `F/TrafficTable.tsx`, `F/table-selection.mjs`).
//!
//! - Columns come from [`AppStore::column_config`] (default order
//!   `method, request, status, time, ssl, device, fields`), plus a flexible trailing filler.
//! - Header: click sorts (asc first, then toggles), drag reorders with a 2px accent insertion line
//!   on the matching edge, ⌥←/→ moves the focused header, the resizer drags/±10 keys/double-click
//!   resets (48–900). Right-click or the filter bar's "Columns" button opens the column chooser.
//! - Rows: ID-based selection (click, ⇧click range, ⌘click toggle, ↑↓ Home End, ⇧↑↓, ⌘A, Esc),
//!   `palette.traffic_selection` fill (§M.10), alternate rows counted from the end, note highlight,
//!   350ms new-row flash (30fps cap), plain colored method/status text (high-contrast `selection_*`
//!   tokens when selected), a 2px left accent bar on selected rows, SSE live pulse dot (shared
//!   clock), hover pin/delete overlay actions (zero layout width at rest).
//! - Row context menu (right-click, ⇧F10) and the selection bar: with ≥2 rows selected, a
//!   one-line bar directly under the table offers the multi-row actions (Copy as cURL, Pin, Save,
//!   Export ▸ one ZIP, Delete with undo) plus a clear button.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::zoom::{self, fixed_px, px};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Disableable as _, Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, AppContext as _, Bounds, ClickEvent,
    Context, DismissEvent, DragMoveEvent, Entity, FocusHandle, Focusable, FontWeight, Global,
    InteractiveElement as _, IntoElement, Modifiers, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Point, Render, Role, ScrollHandle, ScrollStrategy, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Task, UniformListScrollHandle,
    Window, anchored, canvas, deferred, div, point, relative, uniform_list,
};
use streamglass_core::{SseStatus, StateRow};

use super::common::{self, TooltipText as _, icon};
use crate::actions::{
    ActivateRow, ClearSelection, ColumnNarrower, ColumnWider, CopyAsCurl, DeleteSelected,
    ExtendSelectionDown, ExtendSelectionUp, MoveColumnLeft, MoveColumnRight, OpenConnectDevice,
    OpenRowContextMenu, PinSelected, SelectAllRows, SelectFirstRow, SelectLastRow, SelectNextRow,
    SelectPrevRow, Undo, UndoDelete, contexts,
};
use crate::bridge::{ExportKind, ToolId, UtilityWindowRoute};
use crate::components::{
    fade_in, focus_ring_inset_shadow, focusable_button, focusable_button_inset, glass_scope_begin,
    glass_scope_sweep, kbd, menu_button,
};
use crate::prefs::ColumnId;
use crate::state::{
    ActiveOverlay, AppStore, ColumnConfig, NavKey, SelectionInput, SortDirection, SslState,
    StoreEvent, TableSelection, column_value, format_custom_field_chip, format_duration,
    format_request_time, is_sse, is_tunnel, parse_url, protocol, row_device_id, ssl_state,
};
use crate::theme::{
    ActiveStreamglassTheme, Color, RowHighlight, SseDotTone, StreamglassPalette, metrics, motion,
    radii, space, typography,
};
use gpui_kit::component::tooltip::Tooltip;

/// Electron `th{height:29px}`: the column heading row.
const HEADER_HEIGHT: f32 = 29.0;
/// Electron `.empty-state{padding-bottom:55px}`: keeps the card slightly above true center.
const EMPTY_BOTTOM_PAD: f32 = 55.0;
/// Electron `.empty-state p{max-width:280px}`.
const EMPTY_TEXT_MAX_WIDTH: f32 = 280.0;
/// Height of the one-line selection action bar beneath the table.
const BULK_BAR_HEIGHT: f32 = 36.0;
/// Fixed outer halo size for pulsing live SSE dots (centered on the 7px dot).
const SSE_DOT_HALO_SIZE: f32 = 13.0;

/// Empty-state category shown when no traffic rows are visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyStateKind {
    /// No filters active and no captured records yet.
    Ready,
    /// No traffic can arrive: another app holds the proxy port.
    PortUnavailable,
    /// A brand-new search query has not produced its first settled result yet.
    Pending,
    /// Engine search returned an error.
    SearchUnavailable,
    /// Active filters or a settled search matched zero records.
    NoMatches,
}

impl EmptyStateKind {
    fn enter_id(self) -> &'static str {
        match self {
            Self::Ready => "traffic-empty-in-ready",
            Self::PortUnavailable => "traffic-empty-in-port",
            Self::Pending => "traffic-empty-in-pending",
            Self::SearchUnavailable => "traffic-empty-in-unavailable",
            Self::NoMatches => "traffic-empty-in-no-matches",
        }
    }
}

/// Resolved empty-state model for [`TrafficTable`], derived purely from [`AppStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmptyTableState {
    pub kind: EmptyStateKind,
    /// Whether to show the quiet inline searching indicator (only on slow user query changes,
    /// never on background traffic refreshes of an already-settled query).
    pub show_searching: bool,
    pub can_clear: bool,
    pub can_connect_device: bool,
}

impl EmptyTableState {
    #[must_use]
    pub fn from_store(store: &AppStore) -> Self {
        let filtered = store.has_active_filters();
        let has_records = !store.snapshot.records.is_empty();
        let search = &store.filters.search;
        let show_searching = search.show_searching_indicator();
        let kind = if search.error.is_some() {
            EmptyStateKind::SearchUnavailable
        } else if search.is_initial_pending() {
            EmptyStateKind::Pending
        } else if filtered || has_records {
            EmptyStateKind::NoMatches
        } else if store.unavailable_port().is_some() {
            EmptyStateKind::PortUnavailable
        } else {
            EmptyStateKind::Ready
        };
        Self {
            kind,
            show_searching,
            can_clear: kind == EmptyStateKind::NoMatches && filtered,
            can_connect_device: kind == EmptyStateKind::Ready,
        }
    }
}

/// How much of the empty-state card fits in the table body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmptyDensity {
    /// Icon, title, description and button.
    Full,
    /// Title, description and button.
    Compact,
    /// Title and button.
    Minimal,
}

impl EmptyDensity {
    /// Picks the density for `height` logical pixels below the column header.
    fn for_height(height: f32) -> Self {
        if height >= 250. {
            Self::Full
        } else if height >= 150. {
            Self::Compact
        } else {
            Self::Minimal
        }
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// POSIX single-quote a shell argument (`'` → `'\''`). Delegates to the engine's helper so
/// every "Copy as cURL" path quotes identically.
pub fn shell_quote(value: &str) -> String {
    streamglass_core::shell_single_quote(value)
}

/// Local cURL builder, used when the engine cannot produce one (offline fallback for
/// multi-row copies). `GET` without a body omits `-X`. Every interpolated value (method, URL,
/// headers, body) is shell-quoted; the body uses `--data-raw` so a leading `@` is never read as
/// a local file name, and header lines starting with `@` (which curl reads as a file) are
/// dropped.
pub fn build_curl(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&str>,
) -> String {
    let method = method.trim().to_ascii_uppercase();
    let mut parts = vec!["curl".to_string()];
    if !(method.is_empty() || method == "GET" && body.is_none()) {
        parts.push(format!("-X {}", shell_quote(&method)));
    }
    if url.starts_with('-') {
        parts.push(format!("--url {}", shell_quote(url)));
    } else {
        parts.push(shell_quote(url));
    }
    for (name, value) in headers {
        if name.trim_start().starts_with('@') {
            continue;
        }
        parts.push(format!("-H {}", shell_quote(&format!("{name}: {value}"))));
    }
    if let Some(body) = body.filter(|b| !b.is_empty()) {
        parts.push(format!("--data-raw {}", shell_quote(body)));
    }
    parts.join(" \\\n  ")
}

/// Clipboard text and toast for "Copy URL": one URL per line.
pub fn copy_url_payload(urls: &[String]) -> (String, String) {
    let toast = if urls.len() == 1 {
        "Copied URL".to_string()
    } else {
        format!("Copied {} URLs", urls.len())
    };
    (urls.join("\n"), toast)
}

/// Several commands copied together (one blank line between them).
pub fn join_curl_commands(commands: &[String]) -> String {
    commands
        .iter()
        .map(|c| c.trim_end())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Clipboard toast for a cURL copy.
pub fn curl_toast(count: usize) -> String {
    if count == 1 {
        "Copied cURL command".into()
    } else {
        format!("Copied {count} cURL commands")
    }
}

/// Width while dragging a resizer, clamped to 48..=900.
pub fn drag_width(start_width: f32, start_x: f32, current_x: f32) -> u32 {
    crate::prefs::clamp_column_width((start_width + current_x - start_x) as f64)
}

/// Drop side for a header reorder: moving right lands after the target, left before it.
pub fn drop_after(columns: &[ColumnId], dragged: ColumnId, target: ColumnId) -> bool {
    let at = |c| columns.iter().position(|x| *x == c);
    matches!((at(dragged), at(target)), (Some(from), Some(to)) if from < to)
}

/// Adjusted scroll Y offset that keeps the anchor row at the same viewport position when new rows
/// arrive while scrolled away from the top. Returns `None` when at the top or unchanged.
fn anchor_scroll_delta(
    offset_y: f32,
    row_height: f32,
    old_anchor_ix: Option<usize>,
    new_anchor_ix: Option<usize>,
) -> Option<(f32, isize)> {
    if offset_y >= -1.0 || row_height <= 0.0 {
        return None;
    }
    let (old_ix, new_ix) = (old_anchor_ix?, new_anchor_ix?);
    if old_ix == new_ix {
        return None;
    }
    let delta = new_ix as isize - old_ix as isize;
    let new_y = (offset_y - delta as f32 * row_height).min(0.0);
    Some((new_y, delta))
}

/// Width past the right edge of a horizontal scroller (`offset` is zero or negative).
fn hidden_right_width(max_offset: f32, offset: f32) -> f32 {
    (max_offset + offset).max(0.0)
}

/// How much of the selection bar fits in a table of this width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BulkBarDensity {
    /// Labels and shortcut hints.
    Full,
    /// Labels only.
    Labels,
    /// Icons only (labels move to tooltips).
    Icons,
}

fn bulk_bar_density(width: Option<f32>) -> BulkBarDensity {
    match width {
        Some(w) if w < 520.0 => BulkBarDensity::Icons,
        Some(w) if w < 660.0 => BulkBarDensity::Labels,
        _ => BulkBarDensity::Full,
    }
}

/// Label for the floating jump-to-latest pill shown when new rows arrive above the viewport.
fn new_requests_label(count: usize) -> String {
    if count == 1 {
        "1 new request ↑".to_string()
    } else {
        format!("{count} new requests ↑")
    }
}

/// Count how many custom-field chips fit inside `available_width` px, reserving room for a `+N`
/// overflow badge when any chips are hidden. Always shows at least one chip (which may ellipsis).
fn visible_field_chips(chips: &[String], available_width: f32) -> (usize, usize) {
    if chips.is_empty() {
        return (0, 0);
    }
    let overflow_reserve = 30.0;
    let gap = space::XS;
    let mut used = 0.0;
    let mut shown = 0;
    for (ix, chip) in chips.iter().enumerate() {
        let est_w = chip.chars().count() as f32 * 6.5 + 14.0;
        let step = if ix == 0 { est_w } else { gap + est_w };
        let remaining_after = chips.len() - (ix + 1);
        let limit = if remaining_after > 0 {
            available_width - overflow_reserve
        } else {
            available_width
        };
        if ix == 0 || used + step <= limit {
            used += step;
            shown += 1;
        } else {
            break;
        }
    }
    (shown, chips.len() - shown)
}

/// Header tooltip summarizing sort and keyboard reorder controls.
fn header_tooltip(label: &str) -> String {
    format!("{label} — click to sort · drag or ⌥←/→ to reorder")
}

/// Horizontal padding shared by header and body cells (narrow columns get less so the sort glyph
/// and values still fit).
fn cell_pad(width: f32) -> f32 {
    if width <= 60.0 { space::MD } else { space::LG }
}

/// Horizontal space in a context menu row outside its text: menu padding, item padding and
/// the icon column.
const CONTEXT_MENU_TEXT_INSET: f32 = 48.0;

/// Header sort glyph: `↕` (none), `↑`, `↓`.
pub fn sort_glyph(sort: Option<SortDirection>) -> &'static str {
    sort.map(SortDirection::glyph).unwrap_or("↕")
}

/// Column chooser rows: every column in source order with its visibility.
pub fn column_choices(visible: &[ColumnId]) -> Vec<(ColumnId, bool)> {
    ColumnId::ALL
        .iter()
        .map(|c| (*c, visible.contains(c)))
        .collect()
}

/// Total table width for the resolved columns (filler excluded).
pub fn table_content_width(columns: &[ColumnConfig]) -> f32 {
    columns.iter().map(|c| c.width).sum::<f32>()
}

/// Mouse click → selection input (⇧ range, ⌘/Ctrl toggle).
pub fn click_input(id: String, modifiers: Modifiers) -> SelectionInput {
    SelectionInput::Click {
        id,
        shift: modifiers.shift,
        toggle: modifiers.platform || modifiers.control,
    }
}

/// Esc: collapse a multi-selection first, then deselect.
pub fn escape_input(selection: &TableSelection) -> SelectionInput {
    if selection.bulk_count() >= 2 {
        SelectionInput::ClearMulti
    } else {
        SelectionInput::None
    }
}

/// Right-click keeps a multi-selection that contains the row; otherwise selects only that row.
pub fn context_menu_input(selection: &TableSelection, id: &str) -> Option<SelectionInput> {
    (!(selection.bulk_count() >= 2 && selection.selected_ids.contains(id)))
        .then(|| SelectionInput::Only(id.to_string()))
}

/// `row-alt`: every other row counted from the end (new rows append without restriping).
pub fn row_alt(index: usize, len: usize) -> bool {
    (len.saturating_sub(1).saturating_sub(index)) % 2 == 1
}

/// SSE dot tone from the engine stream status.
pub fn sse_tone(status: Option<SseStatus>) -> SseDotTone {
    match status {
        None | Some(SseStatus::Connecting) => SseDotTone::Pending,
        Some(SseStatus::Open | SseStatus::Streaming) => SseDotTone::Live,
        Some(SseStatus::ServerClosed | SseStatus::ClientClosed) => SseDotTone::Done,
        Some(SseStatus::ServerDropped | SseStatus::StreamReset | SseStatus::ProxyClosed) => {
            SseDotTone::Warn
        }
        Some(SseStatus::Error) => SseDotTone::Bad,
    }
}

/// Request cell: (primary, secondary) — path+query then host; tunnels show `host:port` /
/// "HTTPS connection".
pub fn request_cell_text(row: &StateRow) -> (String, String) {
    if is_tunnel(row) {
        let host = row.host.clone().unwrap_or_else(|| row.url.clone());
        let host = match row.port {
            Some(port) if !host.contains(':') => format!("{host}:{port}"),
            _ => host,
        };
        return (host, "HTTPS connection".into());
    }
    match parse_url(&row.url) {
        Some(url) => (format!("{}{}", url.pathname, url.search), url.host),
        None => (row.url.clone(), String::new()),
    }
}

/// Host markers: ` · Note`, ` ⚠ TLS`, ` · N failed checks`.
pub fn request_markers(row: &StateRow) -> String {
    let mut out = String::new();
    if row
        .annotation
        .as_ref()
        .is_some_and(|a| !a.note.trim().is_empty())
    {
        out.push_str(" · Note");
    }
    if row.tls_failure.is_some() {
        out.push_str(" ⚠ TLS");
    }
    if let Some(failed) = row
        .assertion_summary
        .as_ref()
        .map(|a| a.fail)
        .filter(|f| *f > 0)
    {
        out.push_str(&format!(
            " · {failed} failed check{}",
            if failed == 1 { "" } else { "s" }
        ));
    }
    out
}

/// Whether the record's content can be exported/replayed (not a tunnel, not encrypted).
pub fn row_decrypted(row: &StateRow) -> bool {
    !is_tunnel(row) && row.is_encrypted != Some(true)
}

// ---------------------------------------------------------------------------
// Column chooser entry point (filter bar "Columns" button)
// ---------------------------------------------------------------------------

/// Where the next column chooser should open (`None` = top-right of the table), plus the
/// optional trigger button bounds so clicking the button again closes instead of reopening.
#[derive(Default, Clone, Copy)]
struct PendingColumnMenu {
    origin: Option<Point<Pixels>>,
    trigger: Option<Bounds<Pixels>>,
}

impl Global for PendingColumnMenu {}

/// Open the "Table columns" chooser; the mounted [`TrafficTable`] renders it.
pub fn open_column_menu(position: Option<Point<Pixels>>, cx: &mut App) {
    cx.set_global(PendingColumnMenu {
        origin: position,
        trigger: None,
    });
    common::update_store(cx, false, |s, _| s.overlay = ActiveOverlay::ColumnMenu);
}

/// Open (or close if already open) the "Table columns" chooser anchored below `bounds`.
pub fn open_column_menu_at(bounds: Bounds<Pixels>, cx: &mut App) {
    if matches!(crate::store(cx).read(cx).overlay, ActiveOverlay::ColumnMenu) {
        common::update_store(cx, false, |s, _| s.overlay = ActiveOverlay::None);
        return;
    }
    cx.set_global(PendingColumnMenu {
        origin: Some(point(bounds.left(), bounds.bottom() + px(space::SM))),
        trigger: Some(bounds),
    });
    common::update_store(cx, false, |s, _| s.overlay = ActiveOverlay::ColumnMenu);
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ResizeDrag {
    column: ColumnId,
    start_width: f32,
}

#[derive(Clone, Copy)]
struct ReorderDrag(ColumnId);

/// Floating drag preview (a header label, or nothing for resizers).
struct DragGhost {
    label: Option<SharedString>,
    /// Offset from the dragged element's top-left corner to the cursor when the drag started.
    /// GPUI renders the drag view at `mouse_position - cursor_offset`, so offsetting the pill by
    /// `cursor_offset` keeps it anchored right beside the cursor even on full-width table rows.
    cursor_offset: Point<Pixels>,
}

impl DragGhost {
    fn labeled(label: SharedString, cursor_offset: Point<Pixels>) -> Self {
        Self {
            label: Some(label),
            cursor_offset,
        }
    }

    fn empty() -> Self {
        Self {
            label: None,
            cursor_offset: Point::default(),
        }
    }
}

impl Render for DragGhost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = ActiveStreamglassTheme::palette(cx);
        match &self.label {
            Some(label) => div()
                .relative()
                .left(self.cursor_offset.x + fixed_px(12.))
                .top(self.cursor_offset.y - fixed_px(12.))
                .whitespace_nowrap()
                .px(px(space::MD))
                .py(px(space::XS))
                .rounded(px(radii::BADGE))
                .bg(palette.raised.to_hsla())
                .border_1()
                .border_color(palette.accent.to_hsla())
                .text_size(px(typography::COLUMN_HEADING))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.text.to_hsla())
                .child(label.clone()),
            None => div(),
        }
    }
}

struct ResizeState {
    column: ColumnId,
    start_x: f32,
    start_width: f32,
    live: u32,
}

pub struct TrafficTable {
    store: Entity<AppStore>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    /// Horizontal scroll of the column area (drives the overlay scrollbar thumb).
    hscroll: ScrollHandle,
    rows: Rc<Vec<Rc<StateRow>>>,
    bounds: Option<Bounds<Pixels>>,
    flash: FlashSet,
    flash_task: Option<Task<()>>,
    header_focus: HashMap<ColumnId, FocusHandle>,
    resizer_focus: HashMap<ColumnId, FocusHandle>,
    resize: Option<ResizeState>,
    resize_anchor: Option<(ColumnId, f32, f32)>,
    reorder_target: Option<(ColumnId, bool)>,
    hovered_header: Option<ColumnId>,
    hovered_row: Option<String>,
    hovered_pin: Option<String>,
    unseen_new_count: usize,
    column_menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    column_menu_trigger: Option<Bounds<Pixels>>,
    column_menu_prev_focus: Option<FocusHandle>,
    column_menu_last_dismiss: Option<(Instant, Bounds<Pixels>)>,
    row_menu: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for TrafficTable {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TrafficTable {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = crate::store(cx);
        let focus = cx.focus_handle().tab_stop(true);
        let subscriptions = vec![
            cx.subscribe_in(&store, window, |this, _, event: &StoreEvent, window, cx| {
                if matches!(event, StoreEvent::Changed) {
                    this.sync_from_store(window, cx);
                    cx.notify();
                }
            }),
            cx.on_focus_in(&focus, window, |_, _, cx| cx.notify()),
            cx.on_focus_out(&focus, window, |_, _, _, cx| cx.notify()),
        ];
        let mut this = Self {
            store,
            focus,
            scroll: UniformListScrollHandle::new(),
            hscroll: ScrollHandle::new(),
            rows: Rc::new(Vec::new()),
            bounds: None,
            flash: FlashSet::default(),
            flash_task: None,
            header_focus: HashMap::new(),
            resizer_focus: HashMap::new(),
            resize: None,
            resize_anchor: None,
            reorder_target: None,
            hovered_header: None,
            hovered_row: None,
            hovered_pin: None,
            unseen_new_count: 0,
            column_menu: None,
            column_menu_trigger: None,
            column_menu_prev_focus: None,
            column_menu_last_dismiss: None,
            row_menu: None,
            _subscriptions: subscriptions,
        };
        this.rebuild_rows(cx);
        this
    }

    /// Focus the table scroll area (table shortcuts apply only after focus, `App.tsx:454`).
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    fn rebuild_rows(&mut self, cx: &App) {
        self.rows = self.store.read(cx).filtered_and_sorted_rows_rc();
    }

    fn sync_from_store(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (incoming, overlay) = {
            let s = self.store.read(cx);
            (s.incoming_ids.clone(), s.overlay.clone())
        };
        let anchor = if !incoming.is_empty() {
            let offset = self.scroll.0.borrow().base_handle.offset();
            let offset_y = f32::from(offset.y);
            let row_h = f32::from(
                self.scroll
                    .0
                    .borrow()
                    .last_item_size
                    .map(|s| s.item.height)
                    .unwrap_or_else(|| px(metrics::ROW_HEIGHT)),
            );
            if offset_y < -1.0 && row_h > 0.0 {
                let old_ix = ((-offset_y) / row_h)
                    .floor()
                    .min(self.rows.len().saturating_sub(1) as f32)
                    as usize;
                self.rows
                    .get(old_ix)
                    .map(|r| (r.id.clone(), old_ix, offset, row_h))
            } else {
                None
            }
        } else {
            None
        };
        self.rebuild_rows(cx);
        if let Some((anchor_id, old_ix, offset, row_h)) = anchor {
            let new_ix = self.rows.iter().position(|r| r.id == anchor_id);
            if let Some((new_y, _)) =
                anchor_scroll_delta(f32::from(offset.y), row_h, Some(old_ix), new_ix)
            {
                self.scroll
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(point(offset.x, gpui_kit::px(new_y)));
            }
            if let Some(ix) = new_ix {
                let added_above = self.rows[..ix]
                    .iter()
                    .filter(|r| incoming.contains(&r.id))
                    .count();
                self.unseen_new_count = self.unseen_new_count.saturating_add(added_above);
            }
        }
        let now = Instant::now();
        let mut added = false;
        for id in incoming {
            added |= self.flash.add(id, now);
        }
        if added {
            self.start_flash_expiry(cx);
        }
        match overlay {
            ActiveOverlay::ColumnMenu if self.column_menu.is_none() => {
                let pending = cx
                    .try_global::<PendingColumnMenu>()
                    .copied()
                    .unwrap_or_default();
                let just_dismissed_trigger = pending
                    .trigger
                    .zip(self.column_menu_last_dismiss)
                    .is_some_and(|(trigger, (at, prev))| {
                        trigger == prev && at.elapsed() < Duration::from_millis(300)
                    });
                if just_dismissed_trigger {
                    self.column_menu_last_dismiss = None;
                    cx.defer(|cx| {
                        common::update_store(cx, false, |s, _| {
                            if matches!(s.overlay, ActiveOverlay::ColumnMenu) {
                                s.overlay = ActiveOverlay::None;
                            }
                        });
                    });
                } else {
                    let origin = pending
                        .origin
                        .unwrap_or_else(|| self.default_menu_origin(window));
                    self.open_column_menu_popup(origin, pending.trigger, window, cx);
                }
            }
            ActiveOverlay::ColumnMenu => {}
            _ => {
                self.column_menu = None;
                self.column_menu_trigger = None;
            }
        }
    }

    /// Run one timer task that drops each highlight once it has been shown for the full flash
    /// time. Under sustained traffic new rows keep arriving, so the task must not be restarted
    /// (and the earlier highlights left to pile up) on every snapshot.
    fn start_flash_expiry(&mut self, cx: &mut Context<Self>) {
        if self.flash_task.is_some() {
            return;
        }
        self.flash_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let wait = this
                    .update(cx, |this, _| this.flash.next_expiry(Instant::now()))
                    .ok()
                    .flatten();
                let Some(wait) = wait else { break };
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |this, cx| {
                    if this.flash.prune(Instant::now()) {
                        cx.notify();
                    }
                });
            }
            let _ = this.update(cx, |this, _| this.flash_task = None);
        }));
    }

    fn jump_to_latest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.unseen_new_count = 0;
        self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn default_menu_origin(&self, window: &Window) -> Point<Pixels> {
        match self.bounds {
            Some(b) => point(
                b.right() - px(metrics::COLUMN_MENU_WIDTH + 8.),
                b.top() + px(space::XS),
            ),
            None => point(
                window.viewport_size().width - px(metrics::COLUMN_MENU_WIDTH + 16.),
                px(120.),
            ),
        }
    }

    fn visible_ids(&self) -> Vec<String> {
        self.rows.iter().map(|r| r.id.clone()).collect()
    }

    fn select(&mut self, input: SelectionInput, cx: &mut Context<Self>) {
        let changed = common::update_store(cx, true, |s, _| s.update_table_selection(input));
        if changed {
            self.scroll_to_focused(cx);
        }
    }

    fn scroll_to_focused(&self, cx: &App) {
        let focused = self.store.read(cx).selection.focused_id.clone();
        if let Some(ix) = focused.and_then(|f| self.rows.iter().position(|r| r.id == f)) {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
    }

    fn targets(&self, cx: &App) -> Vec<String> {
        self.store.read(cx).selection.targets(&self.visible_ids())
    }

    fn row(&self, id: &str) -> Option<&StateRow> {
        self.rows.iter().find(|r| r.id == id).map(|r| &**r)
    }

    // --- commands ---------------------------------------------------------------------

    fn delete_targets(&mut self, cx: &mut Context<Self>) {
        let targets = self.targets(cx);
        common::request_delete(targets, cx);
    }

    pub(super) fn pin_targets(&mut self, cx: &mut Context<Self>) {
        let targets = self.targets(cx);
        let pinned: Vec<bool> = targets
            .iter()
            .filter_map(|id| self.row(id))
            .map(|r| r.pinned)
            .collect();
        common::set_pinned(targets, common::bulk_pin_target(&pinned), cx);
    }

    pub(super) fn copy_curl_targets(&mut self, cx: &mut Context<Self>) {
        let rows: Vec<StateRow> = self
            .targets(cx)
            .iter()
            .filter_map(|id| self.row(id))
            .cloned()
            .collect();
        copy_curl_rows(rows, cx);
    }

    fn activate(&mut self, cx: &mut Context<Self>) {
        let focused = self.store.read(cx).selection.focused_id.clone();
        if let Some(id) = focused {
            self.select(SelectionInput::Only(id), cx);
            common::update_store(cx, true, |s, _| {
                if s.prefs.inspector_hidden {
                    s.set_inspector_hidden(false);
                }
            });
        }
    }

    // --- columns ------------------------------------------------------------------------

    fn header_handle(&mut self, column: ColumnId, cx: &mut Context<Self>) -> FocusHandle {
        self.header_focus
            .entry(column)
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    fn resizer_handle(&mut self, column: ColumnId, cx: &mut Context<Self>) -> FocusHandle {
        self.resizer_focus
            .entry(column)
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    fn focused_column(
        &self,
        map: &HashMap<ColumnId, FocusHandle>,
        window: &Window,
    ) -> Option<ColumnId> {
        map.iter()
            .find(|(_, h)| h.is_focused(window))
            .map(|(c, _)| *c)
    }

    fn move_focused_column(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(column) = self.focused_column(&self.header_focus, window) {
            common::update_store(cx, false, |s, _| s.move_column_by(column, delta));
        }
    }

    fn nudge_focused_column(&mut self, delta: i32, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(column) = self.focused_column(&self.resizer_focus, window) {
            common::update_store(cx, false, |s, _| s.nudge_column(column, delta));
        }
    }

    fn finish_resize(&mut self, cx: &mut Context<Self>) {
        self.resize_anchor = None;
        if let Some(state) = self.resize.take() {
            if state.live != state.start_width.round() as u32 {
                common::update_store(cx, false, |s, _| {
                    s.resize_column(state.column, state.live as f64)
                });
            }
            cx.notify();
        }
    }

    fn open_column_menu_popup(
        &mut self,
        origin: Point<Pixels>,
        trigger: Option<Bounds<Pixels>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let visible = self.store.read(cx).prefs.columns.clone();
        let only_one = visible.len() == 1;
        let menu = PopupMenu::build(window, cx, move |menu, _, _| {
            let mut menu = menu
                .min_w(px(metrics::COLUMN_MENU_WIDTH))
                .max_w(px(metrics::COLUMN_MENU_WIDTH))
                .item(PopupMenuItem::label("Table columns"));
            for (column, on) in column_choices(&visible) {
                let locked = on && only_one;
                menu = menu.item(
                    PopupMenuItem::new(column.label())
                        .checked(on)
                        .disabled(locked)
                        .on_click(move |_, _, cx| {
                            if !locked {
                                common::update_store(cx, false, |s, _| s.toggle_column(column));
                            }
                        }),
                );
            }
            menu.separator().item(
                PopupMenuItem::new("Reset column widths").on_click(|_, _, cx| {
                    common::update_store(cx, false, |s, _| {
                        for column in ColumnId::ALL {
                            s.prefs.reset_column_width(column);
                        }
                        s.save_prefs();
                    })
                }),
            )
        });
        let prev_focus = window.focused(cx);
        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                let dismissed_trigger = this
                    .column_menu_trigger
                    .filter(|b| b.contains(&window.mouse_position()));
                this.column_menu_last_dismiss = dismissed_trigger.map(|b| (Instant::now(), b));
                this.column_menu = None;
                this.column_menu_trigger = None;
                let restore = this
                    .column_menu_prev_focus
                    .take()
                    .unwrap_or_else(|| this.focus.clone());
                common::update_store(cx, false, |s, _| {
                    if matches!(s.overlay, ActiveOverlay::ColumnMenu) {
                        s.overlay = ActiveOverlay::None;
                    }
                });
                restore.focus(window, cx);
                cx.notify();
            });
        menu.focus_handle(cx).focus(window, cx);
        self.column_menu_prev_focus = prev_focus;
        self.column_menu_trigger = trigger;
        self.column_menu = Some((menu, origin, subscription));
    }

    // --- row context menu ---------------------------------------------------------------

    fn open_row_menu(
        &mut self,
        id: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = context_menu_input(&self.store.read(cx).selection, &id);
        if let Some(input) = input {
            self.select(input, cx);
        }
        let Some(row) = self.row(&id).cloned() else {
            return;
        };
        let targets = self.targets(cx);
        let (busy, inspected) = {
            let s = self.store.read(cx);
            let host = row
                .host
                .clone()
                .or_else(|| parse_url(&row.url).map(|u| u.hostname))
                .unwrap_or_default();
            (
                s.busy,
                common::host_inspected(&s.snapshot.settings.settings.tls_domains, &host),
            )
        };
        let decrypted = row_decrypted(&row);
        let curl_rows: Vec<StateRow> = targets
            .iter()
            .filter_map(|id| self.row(id))
            .cloned()
            .collect();
        let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
            let id = row.id.clone();
            let host = row
                .host
                .clone()
                .or_else(|| parse_url(&row.url).map(|u| u.hostname))
                .unwrap_or_default();
            let curl_rows: Vec<StateRow> = curl_rows.clone();
            let url_list: Vec<String> = curl_rows.iter().map(|r| r.url.clone()).collect();
            let pin_ids = targets.clone();
            let save_ids = targets.clone();
            let bundle_ids = targets.clone();
            let delete_ids = targets.clone();
            let many = targets.len() > 1;
            // A plain menu label does not wrap or clip, so long URLs or hints ran past the menu.
            // Keep the request line clipped with an ellipsis and wrap the encrypted notice inside
            // the menu's text column.
            let request_line = SharedString::from(format!("{} {}", row.method, row.url));
            let mut menu = menu
                .min_w(px(metrics::CONTEXT_MENU_WIDTH))
                .max_w(px(metrics::CONTEXT_MENU_WIDTH))
                .item(
                    PopupMenuItem::element(move |_, _| {
                        div()
                            .min_w_0()
                            .max_w(px(metrics::CONTEXT_MENU_WIDTH - CONTEXT_MENU_TEXT_INSET))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(request_line.clone())
                    })
                    .disabled(true),
                );
            if !decrypted {
                let hint_color = ActiveStreamglassTheme::palette(cx).muted.to_hsla();
                let host = host.clone();
                menu = menu
                    .item(
                        PopupMenuItem::element(move |_, _| {
                            div()
                                .min_w_0()
                                .max_w(px(metrics::CONTEXT_MENU_WIDTH - CONTEXT_MENU_TEXT_INSET))
                                .whitespace_normal()
                                .text_size(px(typography::COLUMN_HEADING))
                                .text_color(hint_color)
                                .child("Encrypted. Allowlist this host to inspect it.")
                        })
                        .disabled(true),
                    )
                    .item(
                        PopupMenuItem::new(if inspected {
                            "SSL inspection enabled"
                        } else {
                            "Enable SSL inspection"
                        })
                        .icon(IconName::ShieldCheck)
                        .disabled(busy || inspected || host.is_empty())
                        .on_click(move |_, _, cx| common::enable_tls_inspection(host.clone(), cx)),
                    );
            }
            let replay_id = id.clone();
            let detach_id = id.clone();
            let bp_id = id.clone();
            let script_id = id.clone();
            let export_id = id.clone();
            let export_ids = targets.clone();
            let tools_id = id.clone();
            menu = menu
                .item(
                    PopupMenuItem::new(if many {
                        "Copy as cURL (selected)"
                    } else {
                        "Copy as cURL"
                    })
                    .icon(IconName::Copy)
                    .disabled(!decrypted)
                    .on_click(move |_, _, cx| copy_curl_rows(curl_rows.clone(), cx)),
                )
                .item(
                    PopupMenuItem::new(if many {
                        "Copy URLs (selected)"
                    } else {
                        "Copy URL"
                    })
                    .icon(IconName::Link)
                    .on_click(move |_, _, cx| {
                        let (text, toast) = copy_url_payload(&url_list);
                        common::copy_text(text, &toast, cx)
                    }),
                )
                .item(
                    PopupMenuItem::new("Edit and resend")
                        .icon(IconName::Send)
                        .disabled(!decrypted)
                        .on_click(move |_, _, cx| {
                            common::open_tool(ToolId::Replay, Some(replay_id.clone()), cx)
                        }),
                )
                .item(
                    PopupMenuItem::new("Open in new window")
                        .icon(IconName::ExternalLink)
                        .on_click(move |_, _, cx| {
                            common::route(
                                UtilityWindowRoute::DetachedInspector {
                                    record_id: detach_id.clone(),
                                },
                                cx,
                            )
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new("Add breakpoint")
                        .icon(IconName::ListFilter)
                        .disabled(!decrypted)
                        .on_click(move |_, _, cx| {
                            common::route(
                                UtilityWindowRoute::Breakpoints {
                                    record_id: Some(bp_id.clone()),
                                },
                                cx,
                            )
                        }),
                )
                .item(
                    PopupMenuItem::new("Create JavaScript rule")
                        .icon(IconName::CodeXml)
                        .disabled(!decrypted)
                        .on_click(move |_, _, cx| {
                            common::route(
                                UtilityWindowRoute::Scripts {
                                    record_id: Some(script_id.clone()),
                                },
                                cx,
                            )
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(if row.saved {
                        "Remove from Saved"
                    } else {
                        "Save to sidebar"
                    })
                    .icon(if row.saved {
                        IconName::BookmarkMinus
                    } else {
                        IconName::BookmarkPlus
                    })
                    .on_click(move |_, _, cx| common::set_saved(save_ids.clone(), !row.saved, cx)),
                )
                .item(
                    PopupMenuItem::new(if row.pinned {
                        "Unpin request"
                    } else {
                        "Pin request"
                    })
                    .icon(if row.pinned {
                        IconName::PinOff
                    } else {
                        IconName::Pin
                    })
                    .on_click(move |_, _, cx| common::set_pinned(pin_ids.clone(), !row.pinned, cx)),
                )
                .separator()
                .submenu_with_icon(
                    Some(Icon::new(IconName::ArrowDownToLine)),
                    "Export",
                    window,
                    cx,
                    move |sub, _, _| {
                        // Several selected rows export as one ZIP per format.
                        let export = |label: &'static str, glyph: IconName, kind: ExportKind| {
                            let ids = export_ids.clone();
                            PopupMenuItem::new(if many {
                                format!("{label} (.zip, selected)")
                            } else {
                                label.to_string()
                            })
                            .icon(glyph)
                            .disabled(!decrypted)
                            .on_click(move |_, _, cx| common::export_targets(ids.clone(), kind, cx))
                        };
                        let share_id = export_id.clone();
                        let bundle_ids = bundle_ids.clone();
                        sub.item(export("Export cURL", IconName::Terminal, ExportKind::Curl))
                            .item(export(
                                "Export request",
                                IconName::ArrowUpFromLine,
                                ExportKind::Request,
                            ))
                            .item(export(
                                "Export response",
                                IconName::ArrowDownToLine,
                                ExportKind::Response,
                            ))
                            .item(export(
                                "Export SSE stream",
                                IconName::Radio,
                                ExportKind::SseEvents,
                            ))
                            .item(
                                PopupMenuItem::new(if many {
                                    "Export all (.zip, selected)"
                                } else {
                                    "Export all (.zip)"
                                })
                                .icon(IconName::FileArchive)
                                .disabled(!decrypted)
                                .on_click(move |_, _, cx| {
                                    common::export_bundle(bundle_ids.clone(), cx)
                                }),
                            )
                            .separator()
                            .item(
                                PopupMenuItem::new("Redacted export")
                                    .icon(IconName::Share2)
                                    .disabled(!decrypted || many)
                                    .on_click(move |_, _, cx| {
                                        common::open_tool(ToolId::Share, Some(share_id.clone()), cx)
                                    }),
                            )
                    },
                )
                .submenu_with_icon(
                    Some(Icon::new(IconName::Toolbox)),
                    "Tools",
                    window,
                    cx,
                    move |sub, _, _| {
                        let tool = |label: &'static str,
                                    glyph: IconName,
                                    tool: ToolId,
                                    needs_content: bool| {
                            let id = tools_id.clone();
                            PopupMenuItem::new(label)
                                .icon(glyph)
                                .disabled(needs_content && !decrypted)
                                .on_click(move |_, _, cx| {
                                    common::open_tool(tool, Some(id.clone()), cx)
                                })
                        };
                        sub.item(tool(
                            "Save as mock",
                            IconName::PackagePlus,
                            ToolId::CreateMock,
                            true,
                        ))
                        .item(tool(
                            "Note and highlight",
                            IconName::StickyNote,
                            ToolId::Notes,
                            false,
                        ))
                        .item(tool(
                            "Add custom field",
                            IconName::Tags,
                            ToolId::CustomFields,
                            true,
                        ))
                        .item(tool(
                            "Compare captures",
                            IconName::GitCompare,
                            ToolId::Compare,
                            false,
                        ))
                    },
                );
            menu.separator().item(
                PopupMenuItem::new(if many {
                    format!("Delete {} requests", delete_ids.len())
                } else {
                    "Delete request".into()
                })
                .icon(IconName::Trash)
                .danger()
                .on_click(move |_, _, cx| common::request_delete(delete_ids.clone(), cx)),
            )
        });
        let subscription =
            cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, window, cx| {
                this.row_menu = None;
                common::update_store(cx, true, |s, _| {
                    if matches!(s.overlay, ActiveOverlay::RowContextMenu { .. }) {
                        s.overlay = ActiveOverlay::None;
                    }
                });
                this.focus.focus(window, cx);
                cx.notify();
            });
        menu.focus_handle(cx).focus(window, cx);
        self.row_menu = Some((menu, position, subscription));
        common::update_store(cx, true, |s, _| {
            s.overlay = ActiveOverlay::RowContextMenu { record_id: id }
        });
        cx.notify();
    }

    fn open_focused_row_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let focused = self.store.read(cx).selection.focused_id.clone();
        let Some(id) = focused else { return };
        let ix = self.rows.iter().position(|r| r.id == id).unwrap_or(0);
        let origin = self.bounds.map(|b| b.origin).unwrap_or_default();
        let position = point(
            origin.x + px(120.),
            origin.y + px(HEADER_HEIGHT + metrics::ROW_HEIGHT * (ix as f32 + 1.0)),
        );
        self.open_row_menu(id, position, window, cx);
    }

    // --- rendering --------------------------------------------------------------------

    fn render_header(
        &mut self,
        columns: &[ColumnConfig],
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let order: Vec<ColumnId> = columns.iter().map(|c| c.id).collect();
        let mut cells: Vec<AnyElement> = Vec::with_capacity(columns.len() + 2);
        for column in columns {
            let id = column.id;
            let width = self.live_width(column);
            let header_focus = self.header_handle(id, cx);
            let resizer_focus = self.resizer_handle(id, cx);
            let sorted = column.sort.is_some();
            let insertion = self
                .reorder_target
                .filter(|(c, _)| *c == id)
                .map(|(_, after)| after);
            let header_hovered = self.hovered_header == Some(id);
            let resizing = self.resize.as_ref().is_some_and(|r| r.column == id);
            let resize_group = SharedString::from(format!("resize-{}", id.as_str()));
            let order_move = order.clone();
            let order_drop = order.clone();
            let header_palette = *palette;
            let resizer_palette = *palette;
            cells.push(
                div()
                    .id(SharedString::from(format!("col-{}", id.as_str())))
                    .role(Role::Button)
                    .aria_label(column.label)
                    .key_context(contexts::COLUMN_HEADER)
                    .track_focus(&header_focus)
                    .focus_visible(move |s| s.shadow(focus_ring_inset_shadow(&header_palette)))
                    .relative()
                    .flex_none()
                    .w(px(width))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(if width <= 60.0 { space::XXS } else { space::XS }))
                    .pl(px(cell_pad(width)))
                    .pr(px(cell_pad(width)))
                    .overflow_hidden()
                    .cursor_pointer()
                    .tooltip_text(header_tooltip(column.label))
                    .when(sorted, |el| el.bg(palette.selection.to_hsla()))
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered {
                            if this.hovered_header != Some(id) {
                                this.hovered_header = Some(id);
                                cx.notify();
                            }
                        } else if this.hovered_header == Some(id) {
                            this.hovered_header = None;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |_, event: &ClickEvent, _, cx| {
                        if event.standard_click() {
                            common::update_store(cx, false, |s, _| s.sort_by(id));
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            this.column_menu = None;
                            open_column_menu(Some(event.position), cx);
                            this.sync_from_store(window, cx);
                            cx.notify();
                        }),
                    )
                    .on_drag(ReorderDrag(id), move |_, cursor_offset, _, cx| {
                        cx.new(|_| DragGhost::labeled(id.label().into(), cursor_offset))
                    })
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<ReorderDrag>, _, cx| {
                            let dragged = event.drag(cx).0;
                            if dragged == id || !event.bounds.contains(&event.event.position) {
                                return;
                            }
                            let target = Some((id, drop_after(&order_move, dragged, id)));
                            if this.reorder_target != target {
                                this.reorder_target = target;
                                cx.notify();
                            }
                        },
                    ))
                    .on_drop(cx.listener(move |this, drag: &ReorderDrag, _, cx| {
                        this.reorder_target = None;
                        let after = drop_after(&order_drop, drag.0, id);
                        common::update_store(cx, false, |s, _| s.move_column(drag.0, id, after));
                    }))
                    .when_some(insertion, |el, after| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .when(after, |d| d.right_0())
                                .when(!after, |d| d.left_0())
                                .w(px(2.))
                                .bg(palette.accent.to_hsla()),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_color(
                                if sorted {
                                    palette.selection_text
                                } else {
                                    palette.muted
                                }
                                .to_hsla(),
                            )
                            .child(SharedString::from(column.label)),
                    )
                    .when(sorted, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .text_color(palette.selection_icon.to_hsla())
                                .child(SharedString::from(sort_glyph(column.sort))),
                        )
                    })
                    .when(!sorted && header_hovered, |el| {
                        // Overlay `↕` only while hovered so idle labels keep the full column width.
                        el.child(
                            div()
                                .absolute()
                                .right(px(cell_pad(width)))
                                .top_0()
                                .bottom_0()
                                .flex()
                                .items_center()
                                .pl(px(space::XXS))
                                .bg(palette.hover.to_hsla())
                                .text_color(palette.muted.to_hsla())
                                .child(SharedString::from(sort_glyph(None))),
                        )
                    })
                    .child(
                        div()
                            .id(SharedString::from(format!("resize-{}", id.as_str())))
                            .group(resize_group.clone())
                            .role(Role::Button)
                            .aria_label(format!("Resize {} column", column.label))
                            .key_context(contexts::COLUMN_RESIZER)
                            .track_focus(&resizer_focus)
                            .focus_visible(move |s| {
                                s.shadow(focus_ring_inset_shadow(&resizer_palette))
                            })
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .right(px(0.0))
                            .w(px(metrics::COLUMN_RESIZER_WIDTH))
                            .flex()
                            .items_center()
                            .justify_end()
                            .cursor_col_resize()
                            .tooltip_text("Drag to resize · ←/→ · double-click to reset")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.resizer_focus.get(&id).inspect(|h| h.focus(window, cx));
                                    this.resize_anchor =
                                        Some((id, zoom::logical(event.position.x), width));
                                }),
                            )
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                if event.click_count() == 2 {
                                    this.resize = None;
                                    this.resize_anchor = None;
                                    common::update_store(cx, false, |s, _| s.reset_column(id));
                                }
                            }))
                            .on_drag(
                                ResizeDrag {
                                    column: id,
                                    start_width: width,
                                },
                                |_, _, _, cx| cx.new(|_| DragGhost::empty()),
                            )
                            .child(
                                div()
                                    .w(px(if resizing { 2.0 } else { 1.0 }))
                                    // Idle: a short divider centered in the header (optical,
                                    // tied to the 29px header); hover/drag: full height accent.
                                    .when_else(resizing, |el| el.h_full(), |el| el.h(px(14.)))
                                    .bg(if resizing {
                                        palette.accent
                                    } else {
                                        palette.line
                                    }
                                    .to_hsla())
                                    .group_hover(resize_group, |s| {
                                        s.w(px(2.0)).h_full().bg(palette.accent.to_hsla())
                                    }),
                            ),
                    )
                    .into_any_element(),
            );
        }
        cells.push(div().flex_1().into_any_element());
        div()
            .id("traffic-header")
            .flex()
            .flex_none()
            .w_full()
            .h(px(HEADER_HEIGHT))
            .border_b_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.panel.to_hsla())
            .text_size(px(typography::COLUMN_HEADING))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.muted.to_hsla())
            .children(cells)
    }

    fn live_width(&self, column: &ColumnConfig) -> f32 {
        match &self.resize {
            Some(state) if state.column == column.id => state.live as f32,
            _ => column.width,
        }
    }

    /// How much of the row is scrolled out of view on the right, so row actions stay in view when
    /// the columns are wider than the table.
    fn hidden_right(&self) -> gpui_kit::Pixels {
        fixed_px(hidden_right_width(
            f32::from(self.hscroll.max_offset().x),
            f32::from(self.hscroll.offset().x),
        ))
    }

    fn has_row_focus(&self, window: &Window, cx: &App) -> bool {
        // `contains_focused`: column headers/resizers inside the table keep the selection active.
        self.focus.contains_focused(window, cx) || self.row_menu.is_some()
    }

    fn render_rows(
        &mut self,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let palette = ActiveStreamglassTheme::palette(cx);
        let mono = common::mono_font(cx);
        let table_focused = self.has_row_focus(window, cx);
        let (columns, selection) = {
            let s = self.store.read(cx);
            let width = self.bounds.map(|b| zoom::logical(b.size.width));
            (s.column_config(width), s.selection.clone())
        };
        let len = self.rows.len();
        let rows = self.rows.clone();
        range
            .filter_map(|ix| rows.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                self.render_row(
                    ix,
                    len,
                    row,
                    &columns,
                    &selection,
                    table_focused,
                    &palette,
                    &mono,
                    cx,
                )
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_row(
        &self,
        ix: usize,
        len: usize,
        row: &StateRow,
        columns: &[ColumnConfig],
        selection: &TableSelection,
        table_focused: bool,
        palette: &StreamglassPalette,
        mono: &SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = selection.is_selected(&row.id);
        let tone = RowSelectionTone::of(selected, table_focused);
        let active_selected = tone == RowSelectionTone::Active;
        let highlight = row
            .annotation
            .as_ref()
            .and_then(|a| RowHighlight::parse(&a.color));
        let background = match tone {
            RowSelectionTone::Active => palette.traffic_selection,
            RowSelectionTone::Inactive => palette.traffic_selection_inactive,
            RowSelectionTone::Unselected => {
                if let Some(h) = highlight {
                    palette.highlight_color(h)
                } else if row_alt(ix, len) {
                    palette.row_b
                } else {
                    palette.row_a
                }
            }
        };
        let note = row
            .annotation
            .as_ref()
            .map(|a| a.note.trim().to_string())
            .filter(|n| !n.is_empty());
        let flash = self.flash.contains(&row.id);
        let id = row.id.clone();
        let click_id = row.id.clone();
        let menu_id = row.id.clone();
        let pinned = row.pinned;
        let row_hovered = self.hovered_row.as_deref() == Some(row.id.as_str());
        let pin_hovered = self.hovered_pin.as_deref() == Some(row.id.as_str());
        let note_ref = note.as_deref();
        let cells = columns.iter().map(|c| {
            let width = self.live_width(c);
            let device_name = (c.id == ColumnId::Device)
                .then(|| self.store.read(cx).device_display_name(row_device_id(row)));
            div()
                .flex_none()
                .w(px(width))
                .h_full()
                .px(px(cell_pad(width)))
                .flex()
                .items_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .child(render_cell(
                    row,
                    c.id,
                    width,
                    palette,
                    mono,
                    active_selected,
                    device_name.as_deref().unwrap_or(""),
                    note_ref,
                ))
                .into_any_element()
        });
        let hover_id = row.id.clone();
        let pin_id = row.id.clone();
        let delete_id = row.id.clone();
        let overlay_bg = if !selected && highlight.is_none() && row_hovered {
            palette.row_hover
        } else {
            background
        };
        let press_bg = palette.selection.opacity(0.6).to_hsla();
        let drag_ids = common::drag_capture_ids(&row.id, selection, &self.rows);
        let drag_label = common::drag_capture_label(row, drag_ids.len());
        let drag_payload = common::DraggedCaptures {
            ids: drag_ids,
            label: drag_label,
        };
        let actions_overlay = (row_hovered || pinned).then(|| {
            let pin_icon = if pinned && !pin_hovered {
                IconName::Pin
            } else if pinned {
                IconName::PinOff
            } else {
                IconName::Pin
            };
            let pin_label = if pinned {
                "Unpin request"
            } else {
                "Pin request"
            };
            let pin_btn = focusable_button_inset(
                div()
                    .id(SharedString::from(format!("pin-{pin_id}")))
                    .aria_label(pin_label)
                    .size(px(metrics::CONTROL_SM))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(radii::BUTTON))
                    .cursor_pointer()
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .active(move |s| s.bg(press_bg))
                    .tooltip_text(pin_label)
                    .when(pinned, |el| {
                        let pin_hover_id = pin_id.clone();
                        el.on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered {
                                if this.hovered_pin.as_deref() != Some(pin_hover_id.as_str()) {
                                    this.hovered_pin = Some(pin_hover_id.clone());
                                    cx.notify();
                                }
                            } else if this.hovered_pin.as_deref() == Some(pin_hover_id.as_str()) {
                                this.hovered_pin = None;
                                cx.notify();
                            }
                        }))
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        common::set_pinned(vec![pin_id.clone()], !pinned, cx);
                    })
                    .child(icon(
                        pin_icon,
                        metrics::ICON_MD,
                        match (pinned, active_selected) {
                            (true, true) => palette.selection_icon,
                            (true, false) => palette.accent,
                            (false, true) => palette.selection_muted,
                            (false, false) => palette.muted,
                        },
                    )),
                palette,
            );
            div()
                .absolute()
                .right(self.hidden_right())
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .gap(px(space::XXS))
                .pl(px(space::XS))
                .pr(px(space::SM))
                .bg(overlay_bg.to_hsla())
                .child(pin_btn)
                .when(row_hovered, |el| {
                    el.child(focusable_button_inset(
                        div()
                            .id(SharedString::from(format!("delete-{delete_id}")))
                            .aria_label("Delete request")
                            .size(px(metrics::CONTROL_SM))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BUTTON))
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.hover.to_hsla()))
                            .active(move |s| s.bg(press_bg))
                            .tooltip_text("Delete request")
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                common::request_delete(vec![delete_id.clone()], cx);
                            })
                            .child(icon(
                                IconName::Trash,
                                metrics::ICON_MD,
                                if active_selected {
                                    palette.selection_muted
                                } else {
                                    palette.muted
                                },
                            )),
                        palette,
                    ))
                })
        });
        div()
            .id(SharedString::from(format!("row-{id}")))
            .relative()
            .flex()
            .w_full()
            .h(px(metrics::ROW_HEIGHT))
            .items_center()
            .cursor_pointer()
            .bg(background.to_hsla())
            .when(!selected && highlight.is_none(), |el| {
                el.hover(|s| s.bg(palette.row_hover.to_hsla()))
            })
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    if this.hovered_row.as_deref() != Some(hover_id.as_str()) {
                        this.hovered_row = Some(hover_id.clone());
                        cx.notify();
                    }
                } else if this.hovered_row.as_deref() == Some(hover_id.as_str()) {
                    this.hovered_row = None;
                    if this.hovered_pin.as_deref() == Some(hover_id.as_str()) {
                        this.hovered_pin = None;
                    }
                    cx.notify();
                }
            }))
            .on_drag(drag_payload, |drag, cursor_offset, _, cx| {
                cx.new(|_| DragGhost::labeled(drag.label.clone(), cursor_offset))
            })
            // `tr.selected{box-shadow:inset 2px 0 var(--accent)}`: square row + 2px accent bar
            // (dimmed when the table does not have focus).
            .when(selected, |el| {
                let bar = if active_selected {
                    palette.accent
                } else {
                    palette.line_strong
                };
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.))
                        .bg(bar.to_hsla()),
                )
            })
            .text_color(
                if active_selected {
                    palette.selection_text
                } else {
                    palette.text
                }
                .to_hsla(),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.focus.focus(window, cx);
                this.select(click_input(click_id.clone(), event.modifiers()), cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.focus.focus(window, cx);
                    this.open_row_menu(menu_id.clone(), event.position, window, cx);
                }),
            )
            .when(flash, |el| {
                el.child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(palette.incoming_flash().to_hsla())
                        .with_animation(
                            SharedString::from(format!("flash-{id}")),
                            Animation::new(Duration::from_millis(motion::ROW_FLASH_MS))
                                .with_max_fps(motion::ROW_FLASH_MAX_FPS),
                            // Quadratic ease-out: the flash is bright at once, then settles.
                            |el, delta| el.opacity((1.0 - delta).powi(2)),
                        ),
                )
            })
            .children(cells)
            .when_some(note, |el, note| el.tooltip_text(note))
            .child(div().flex_1())
            .children(actions_overlay)
            .into_any_element()
    }

    /// One-line selection bar rendered directly below the table when two or more rows are
    /// selected so no traffic rows are covered.
    fn render_bulk_bar(
        &self,
        count: usize,
        palette: &StreamglassPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let targets = self.targets(cx);
        let rows: Vec<&StateRow> = targets.iter().filter_map(|id| self.row(id)).collect();
        let pin = common::bulk_pin_target(&rows.iter().map(|r| r.pinned).collect::<Vec<_>>());
        let save = !rows.iter().all(|r| r.saved);
        let decrypted = rows.iter().any(|r| row_decrypted(r));
        let has_events = rows.iter().any(|r| r.is_sse || r.event_count > 0);
        let press_bg = palette.selection.opacity(0.6).to_hsla();
        let density = bulk_bar_density(self.bounds.map(|b| zoom::logical(b.size.width)));
        let bar_button = |id: &'static str,
                          glyph: IconName,
                          label: SharedString,
                          hint: Option<&'static str>,
                          tone: Color,
                          enabled: bool| {
            let fg = if enabled { tone } else { palette.muted };
            focusable_button(
                div()
                    .id(id)
                    .aria_label(label.clone())
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .h(px(metrics::CONTROL_SM))
                    .px(px(space::MD))
                    .rounded(px(radii::BUTTON))
                    .text_size(px(typography::BASE))
                    .text_color(fg.to_hsla())
                    .when(enabled, |d| {
                        d.cursor_pointer()
                            .hover(|s| s.bg(palette.hover.to_hsla()))
                            .active(move |s| s.bg(press_bg))
                    })
                    .when(!enabled, |d| d.opacity(0.45))
                    .child(icon(glyph, metrics::ICON_MD, fg))
                    .when(density != BulkBarDensity::Icons, |d| d.child(label))
                    .when(density == BulkBarDensity::Full, |d| {
                        d.children(hint.map(|h| kbd(h, palette)))
                    }),
                palette,
            )
        };
        let (pin_ids, save_ids, bundle_ids, export_ids) = (
            targets.clone(),
            targets.clone(),
            targets.clone(),
            targets.clone(),
        );
        let export_btn = if density == BulkBarDensity::Icons {
            Button::new("bulk-export")
                .icon(IconName::Download)
                .tooltip("Export")
                .small()
                .ghost()
        } else {
            menu_button("bulk-export", "Export", palette)
        };
        let export_btn = export_btn.disabled(!decrypted).dropdown_menu_with_anchor(
            Anchor::BottomLeft,
            move |menu, _, _| {
                let bundle_ids = bundle_ids.clone();
                let export_item = |label: &'static str, glyph: IconName, kind, on: bool| {
                    let ids = export_ids.clone();
                    PopupMenuItem::new(label)
                        .icon(glyph)
                        .disabled(!on || !decrypted)
                        .on_click(move |_, _, cx| common::export_targets(ids.clone(), kind, cx))
                };
                menu.item(
                    PopupMenuItem::new("Everything (.zip)")
                        .icon(IconName::FileArchive)
                        .disabled(!decrypted)
                        .on_click(move |_, _, cx| common::export_bundle(bundle_ids.clone(), cx)),
                )
                .separator()
                .item(export_item(
                    "cURL",
                    IconName::Terminal,
                    ExportKind::Curl,
                    true,
                ))
                .item(export_item(
                    "Requests",
                    IconName::ArrowUpFromLine,
                    ExportKind::Request,
                    true,
                ))
                .item(export_item(
                    "Responses",
                    IconName::ArrowDownToLine,
                    ExportKind::Response,
                    true,
                ))
                .item(export_item(
                    "SSE streams",
                    IconName::Radio,
                    ExportKind::SseEvents,
                    has_events,
                ))
            },
        );
        let bar = div()
            .id("bulk-menu")
            .key_context(contexts::TRAFFIC_TABLE)
            .flex_none()
            .w_full()
            .h(px(BULK_BAR_HEIGHT))
            .px(px(space::LG))
            .flex()
            .items_center()
            .gap(px(space::XS))
            .border_t_1()
            .border_color(palette.line.to_hsla())
            .bg(palette.raised.to_hsla())
            .text_size(px(typography::BASE))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .pr(px(space::SM))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text.to_hsla())
                            .child(SharedString::from(if density == BulkBarDensity::Icons {
                                count.to_string()
                            } else {
                                format!("{count} selected")
                            })),
                    )
                    .child(focusable_button(
                        div()
                            .id("bulk-clear")
                            .aria_label("Clear selection")
                            .size(px(metrics::CONTROL_SM))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(radii::BUTTON))
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.hover.to_hsla()))
                            .active(move |s| s.bg(press_bg))
                            .tooltip(|window, cx| {
                                Tooltip::new("Clear selection (Esc)").build(window, cx)
                            })
                            .child(icon(IconName::X, metrics::ICON_SM, palette.text_secondary))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select(SelectionInput::ClearMulti, cx);
                            })),
                        palette,
                    )),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(1.))
                    .h(px(16.))
                    .mr(px(space::XS))
                    .bg(palette.line.to_hsla()),
            )
            // Delete stays in view; the other actions scroll if even the icons don't fit.
            .child(
                div()
                    .id("bulk-actions")
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .flex()
                    .items_center()
                    .gap(px(space::XS))
                    .child(
                        bar_button(
                            "bulk-curl",
                            IconName::Copy,
                            "cURL".into(),
                            Some("⌘C"),
                            palette.text,
                            decrypted,
                        )
                        .tooltip_text("Copy as cURL (⌘C)")
                        .when(decrypted, |d| {
                            d.on_click(cx.listener(|this, _, _, cx| this.copy_curl_targets(cx)))
                        }),
                    )
                    .child(
                        bar_button(
                            "bulk-pin",
                            if pin { IconName::Pin } else { IconName::PinOff },
                            if pin { "Pin" } else { "Unpin" }.into(),
                            Some("⌘D"),
                            palette.text,
                            true,
                        )
                        .tooltip_text(if pin {
                            "Pin selected (⌘D)"
                        } else {
                            "Unpin selected (⌘D)"
                        })
                        .on_click(move |_, _, cx| common::set_pinned(pin_ids.clone(), pin, cx)),
                    )
                    .child(
                        bar_button(
                            "bulk-save",
                            if save {
                                IconName::BookmarkPlus
                            } else {
                                IconName::BookmarkMinus
                            },
                            if save { "Save" } else { "Unsave" }.into(),
                            None,
                            palette.text,
                            true,
                        )
                        .tooltip_text(if save {
                            "Save to sidebar"
                        } else {
                            "Remove from Saved"
                        })
                        .on_click(move |_, _, cx| common::set_saved(save_ids.clone(), save, cx)),
                    )
                    .child(div().flex_none().child(export_btn)),
            )
            .child(
                bar_button(
                    "bulk-delete",
                    IconName::Trash,
                    format!("Delete {count}").into(),
                    Some("⌘⌫"),
                    palette.danger,
                    true,
                )
                .tooltip_text("Delete selected requests (⌘⌫, with undo)")
                .on_click(cx.listener(|this, _, _, cx| this.delete_targets(cx))),
            );
        fade_in(bar, "bulk-menu-in", motion::FAST_MS).into_any_element()
    }

    /// The empty-state card. It is NOT part of the horizontally scrolling content: the caller
    /// mounts it as an absolutely positioned sibling of `#traffic-hscroll` (inside a `relative`
    /// wrapper), so it stays centered in the visible traffic pane and can never be clipped or
    /// scrolled away. Mirrors `.empty-state{position:absolute;inset:29px 15px 0;gap:12px;
    /// padding-bottom:55px}` and `.empty-state p{max-width:280px;text-align:center}`.
    fn render_empty(&self, palette: &StreamglassPalette, cx: &App) -> AnyElement {
        let state = EmptyTableState::from_store(self.store.read(cx));
        // Fit the card to the pane: a short table (inspector docked below, small window) drops
        // the icon, then the description, instead of spilling over the header and filter bar.
        let avail = self
            .bounds
            .map_or(f32::MAX, |b| zoom::logical(b.size.height) - HEADER_HEIGHT);
        let density = EmptyDensity::for_height(avail);
        let full = density == EmptyDensity::Full;

        if state.kind == EmptyStateKind::Pending {
            // Brand-new query whose first result has not landed yet: stay blank during the short
            // delay so fast searches never flash, then show a quiet inline spinner + muted text.
            return div()
                .id("traffic-empty")
                .absolute()
                .left(px(15.))
                .right(px(15.))
                .top(px(HEADER_HEIGHT))
                .bottom_0()
                .overflow_hidden()
                .when(full, |d| d.pb(px(EMPTY_BOTTOM_PAD)))
                .flex()
                .items_center()
                .justify_center()
                .when(state.show_searching, |d| {
                    d.child(
                        div()
                            .id("traffic-empty-searching")
                            .h(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(space::XS))
                            .text_size(px(typography::BADGE))
                            .text_color(palette.muted.to_hsla())
                            .child(
                                Spinner::new()
                                    .icon(Icon::new(IconName::LoaderCircle))
                                    .color(palette.muted.to_hsla())
                                    .with_size(px(12.)),
                            )
                            .child(SharedString::from("Searching")),
                    )
                })
                .into_any_element();
        }

        let port = self.store.read(cx).unavailable_port();
        let (title, body, glyph) = match state.kind {
            EmptyStateKind::PortUnavailable => (
                port.map_or_else(
                    || SharedString::from("The proxy port is in use"),
                    |port| SharedString::from(format!("Port {port} is in use")),
                ),
                "Another app, such as Proxyman or Charles, is probably using it. Quit that app and try again, or use a different port.",
                IconName::Activity,
            ),
            EmptyStateKind::SearchUnavailable => (
                "Search unavailable".into(),
                "The engine could not run this search.",
                IconName::Activity,
            ),
            EmptyStateKind::NoMatches => (
                "No matching requests".into(),
                "Adjust or clear the filters to see more traffic.",
                IconName::SearchX,
            ),
            EmptyStateKind::Ready | EmptyStateKind::Pending => (
                "Ready when you are".into(),
                "Connect a device to see HTTP requests, HTTPS connections, and live event streams.",
                IconName::Activity,
            ),
        };
        let inline_searching = || {
            div()
                .id("traffic-empty-searching")
                .flex()
                .items_center()
                .justify_center()
                .gap(px(space::XS))
                .text_size(px(typography::BADGE))
                .text_color(palette.muted.to_hsla())
                .child(
                    Spinner::new()
                        .icon(Icon::new(IconName::LoaderCircle))
                        .color(palette.muted.to_hsla())
                        .with_size(px(12.)),
                )
                .child(SharedString::from("Searching"))
        };
        let primary = |id: &'static str, label: &'static str, run: fn(&mut Window, &mut App)| {
            focusable_button(
                div()
                    .id(id)
                    .h(px(metrics::TOOL_BUTTON_HEIGHT))
                    .flex_none()
                    .px(px(space::XL))
                    .flex()
                    .items_center()
                    .rounded(px(radii::BUTTON))
                    .cursor_pointer()
                    .bg(palette.accent.to_hsla())
                    .hover(|s| s.bg(palette.primary_hover().to_hsla()))
                    .active(|s| s.bg(palette.accent.opacity(0.85).to_hsla()))
                    .text_color(palette.q_on_accent.to_hsla())
                    .font_weight(FontWeight::SEMIBOLD)
                    .on_click(move |_, window, cx| run(window, cx))
                    .child(SharedString::from(label)),
                palette,
            )
        };
        let secondary = |id: &'static str, label: &'static str, run: fn(&mut App)| {
            focusable_button(
                div()
                    .id(id)
                    .h(px(metrics::TOOL_BUTTON_HEIGHT))
                    .flex_none()
                    .px(px(space::XL))
                    .flex()
                    .items_center()
                    .rounded(px(radii::BUTTON))
                    .cursor_pointer()
                    .border_1()
                    .border_color(palette.line.to_hsla())
                    .text_color(palette.text_secondary.to_hsla())
                    .font_weight(FontWeight::MEDIUM)
                    .hover(|s| s.bg(palette.hover.to_hsla()))
                    .active(|s| s.bg(palette.selection.opacity(0.6).to_hsla()))
                    .on_click(move |_, _, cx| run(cx))
                    .child(SharedString::from(label)),
                palette,
            )
        };
        // Keyed only by the empty-state kind so toggling the subtle searching indicator inside
        // `NoMatches` never swaps the block or replays `fade_in`.
        let enter_id = SharedString::from(state.kind.enter_id());
        fade_in(
            div()
                .id("traffic-empty")
                .absolute()
                .left(px(15.))
                .right(px(15.))
                .top(px(HEADER_HEIGHT))
                .bottom_0()
                .overflow_hidden()
                .when(full, |d| d.pb(px(EMPTY_BOTTOM_PAD)))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(if full { space::LG } else { space::MD }))
                .text_center()
                .text_color(palette.muted.to_hsla())
                .when(full, |d| d.child(icon(glyph, 30., palette.muted)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(space::SM))
                        .child(
                            div()
                                .text_size(px(if full {
                                    typography::H1
                                } else {
                                    typography::BASE + 3.
                                }))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text.to_hsla())
                                .child(title),
                        )
                        .when(
                            density == EmptyDensity::Minimal
                                && state.kind == EmptyStateKind::NoMatches
                                && state.show_searching,
                            |d| d.child(inline_searching()),
                        ),
                )
                .when(density != EmptyDensity::Minimal, |d| {
                    d.child(
                        div()
                            .max_w(px(EMPTY_TEXT_MAX_WIDTH))
                            .text_size(px(typography::BASE))
                            .text_center()
                            .child(SharedString::from(body)),
                    )
                })
                // Fixed-height quiet status slot keeps vertical height invariant when a slow
                // user query change toggles the muted inline searching indicator.
                .when(
                    state.kind == EmptyStateKind::NoMatches && density != EmptyDensity::Minimal,
                    |d| {
                        d.child(
                            div()
                                .h(px(18.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when(state.show_searching, |slot| slot.child(inline_searching())),
                        )
                    },
                )
                .when(state.can_connect_device, |el| {
                    el.child(
                        primary("empty-connect-device", "Connect a device", |window, cx| {
                            window.dispatch_action(Box::new(OpenConnectDevice), cx)
                        })
                        .when(full, |d| d.mt(px(space::MD))),
                    )
                })
                .when(state.can_clear, |el| {
                    el.child(
                        secondary("empty-clear-filters", "Clear filters", |cx| {
                            common::update_store(cx, true, |s, _| s.clear_all_filters())
                        })
                        .when(full, |d| d.mt(px(space::MD))),
                    )
                })
                .when(state.kind == EmptyStateKind::PortUnavailable, |el| {
                    el.child(
                        div()
                            .when(full, |d| d.mt(px(space::MD)))
                            .flex()
                            .flex_none()
                            .gap(px(space::MD))
                            .child(primary("empty-retry-port", "Try again", |_, cx| {
                                common::toggle_capture(cx)
                            }))
                            .child(secondary(
                                "empty-change-port",
                                "Change port",
                                common::open_proxy_settings,
                            )),
                    )
                }),
            enter_id,
            motion::CONTENT_SWAP_MS,
        )
        .into_any_element()
    }
}

/// ⌘C / "Copy as cURL": the engine command for one row; several rows are joined, falling back
/// to [`build_curl`] for any row the engine cannot format. Tunnels/encrypted rows are skipped.
fn copy_curl_rows(rows: Vec<StateRow>, cx: &mut App) {
    let rows: Vec<StateRow> = rows
        .into_iter()
        .filter(|r| common::can_copy_curl(Some(r), false))
        .collect();
    match rows.as_slice() {
        [] => {}
        [row] => common::copy_curl(row.id.clone(), cx),
        _ => common::bridge_task(
            cx,
            move |bridge| {
                Ok(rows
                    .iter()
                    .map(|r| {
                        bridge
                            .curl_command(r.id.clone())
                            .unwrap_or_else(|_| build_curl(&r.method, &r.url, &[], None))
                    })
                    .collect::<Vec<_>>())
            },
            |commands, cx| {
                let toast = curl_toast(commands.len());
                common::copy_text(join_curl_commands(&commands), &toast, cx)
            },
        ),
    }
}

/// One cell's content.
#[allow(clippy::too_many_arguments)]
fn render_cell(
    row: &StateRow,
    column: ColumnId,
    width: f32,
    palette: &StreamglassPalette,
    mono: &SharedString,
    selected: bool,
    device_name: &str,
    note: Option<&str>,
) -> AnyElement {
    let muted = if selected {
        palette.selection_muted
    } else {
        palette.muted
    };
    let text = |value: String| {
        let tip = (!value.is_empty()).then(|| SharedString::from(value.clone()));
        div()
            .id(SharedString::from(format!(
                "cell-{}-{}",
                column.as_str(),
                row.id
            )))
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .when_some(tip, |el, t| el.tooltip_text(t))
            .child(SharedString::from(value))
            .into_any_element()
    };
    // Timings read as muted tabular mono text so a column of durations scans cleanly; a missing
    // value is a dim dash.
    let mono_text = |value: String| {
        div()
            .min_w_0()
            .overflow_hidden()
            .text_ellipsis()
            .font_family(mono.clone())
            .text_size(px(typography::CELL_TIME))
            .text_color(muted.to_hsla())
            .child(SharedString::from(value))
            .into_any_element()
    };
    match column {
        ColumnId::Method => {
            // Plain colored mono text, no pill; selected rows switch to `selection_*` tokens.
            let tone = if selected {
                palette.method_color_selected(&row.method)
            } else {
                palette.method_color(&row.method)
            };
            let sse = is_sse(row);
            div()
                .flex()
                .items_center()
                .min_w_0()
                .gap(px(space::SM))
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(tone.to_hsla())
                        .text_size(px(typography::CELL_METHOD))
                        .font_weight(FontWeight::SEMIBOLD)
                        .font_family(mono.clone())
                        .child(SharedString::from(if sse {
                            format!("{} | SSE", row.method)
                        } else {
                            row.method.clone()
                        })),
                )
                .when(sse, |el| {
                    el.child(sse_dot(&row.id, sse_tone(row.sse_status), palette))
                })
                .into_any_element()
        }
        ColumnId::Request => {
            let (primary, secondary) = request_cell_text(row);
            let has_note = row
                .annotation
                .as_ref()
                .is_some_and(|a| !a.note.trim().is_empty());
            let has_tls = row.tls_failure.is_some();
            let failed_checks = row
                .assertion_summary
                .as_ref()
                .map(|a| a.fail)
                .filter(|f| *f > 0);
            let has_markers = has_note || has_tls || failed_checks.is_some();
            let markers = if has_markers {
                request_markers(row)
            } else {
                String::new()
            };
            let tip = match note {
                Some(n) => format!("{n}\n\n{}{}", row.url, markers),
                None => format!("{}{}", row.url, markers),
            };
            let has_secondary = !secondary.is_empty();
            let warn_color = if selected {
                palette.selection_post
            } else {
                palette.q_warn
            };
            let danger_color = if selected {
                palette.selection_danger
            } else {
                palette.danger
            };
            div()
                .id(SharedString::from(format!("req-{}", row.id)))
                .flex()
                .items_baseline()
                .min_w_0()
                .w_full()
                .overflow_hidden()
                .tooltip_text(tip)
                .child(
                    div()
                        .min_w_0()
                        // Keeps its own width up to the cap, so the host shrinks before the path.
                        .when(has_secondary, |el| el.flex_none().max_w(relative(0.65)))
                        .when(!has_secondary, |el| el.flex_1())
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(typography::CELL_PATH))
                        .child(SharedString::from(primary)),
                )
                .when(has_secondary, |el| {
                    el.child(
                        div()
                            .ml(px(space::MD))
                            .flex_shrink_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(typography::CELL_HOST))
                            .text_color(muted.to_hsla())
                            .child(SharedString::from(secondary)),
                    )
                })
                .when(has_note, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .text_size(px(typography::CELL_HOST))
                            .text_color(muted.to_hsla())
                            .child(" · Note"),
                    )
                })
                .when(has_tls, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .text_size(px(typography::CELL_HOST))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(warn_color.to_hsla())
                            .child(" ⚠ TLS"),
                    )
                })
                .when_some(failed_checks, |el, failed| {
                    el.child(
                        div()
                            .flex_none()
                            .whitespace_nowrap()
                            .text_size(px(typography::CELL_HOST))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(danger_color.to_hsla())
                            .child(SharedString::from(format!(
                                " · {failed} failed check{}",
                                if failed == 1 { "" } else { "s" }
                            ))),
                    )
                })
                .into_any_element()
        }
        ColumnId::Id => div()
            .font_family(mono.clone())
            .text_size(px(typography::CELL_TIME))
            .text_color(muted.to_hsla())
            .child(SharedString::from(
                row.seq
                    .map_or_else(|| "—".to_string(), |seq| seq.to_string()),
            ))
            .into_any_element(),
        ColumnId::Time => div()
            .font_family(mono.clone())
            .text_size(px(typography::CELL_TIME))
            .text_color(muted.to_hsla())
            .child(SharedString::from(format_request_time(row.started_at)))
            .into_any_element(),
        ColumnId::Status => match row.status_code {
            Some(code) => {
                // `.status{mono 11px muted}` / `.status.bad{color:var(--danger)}`: no pill.
                let tone = if selected {
                    match code / 100 {
                        4 => palette.selection_post,
                        5 => palette.selection_danger,
                        _ => muted,
                    }
                } else if code >= 400 {
                    palette.status_color(Some(code))
                } else {
                    muted
                };
                div()
                    .text_color(tone.to_hsla())
                    .font_family(mono.clone())
                    .text_size(px(11.))
                    .child(SharedString::from(code.to_string()))
                    .into_any_element()
            }
            None => mono_text("—".into()),
        },
        ColumnId::Duration => mono_text(
            row.duration_ms
                .map(format_duration)
                .unwrap_or_else(|| "—".into()),
        ),
        ColumnId::ServerTime => mono_text(
            row.server_ms
                .map(format_duration)
                .unwrap_or_else(|| "—".into()),
        ),
        ColumnId::Protocol => mono_text(protocol(row).label().into()),
        ColumnId::Device => text(device_name.to_string()),
        ColumnId::Ssl => match ssl_state(row) {
            SslState::Encrypted => icon(IconName::Lock, 13., muted).into_any_element(),
            SslState::Inspected => icon(
                IconName::LockOpen,
                13.,
                if selected {
                    palette.selection_icon
                } else {
                    palette.accent
                },
            )
            .into_any_element(),
            SslState::Plain => mono_text("—".into()),
        },
        ColumnId::Fields => {
            let chips = field_chips(row);
            if chips.is_empty() {
                div().into_any_element()
            } else {
                let tooltip = SharedString::from(chips.join(" · "));
                let avail = (width - 2.0 * cell_pad(width)).max(0.0);
                let (shown, hidden) = visible_field_chips(&chips, avail);
                let chip_bg = palette.accent.mix(Color::TRANSPARENT, 12.0).to_hsla();
                div()
                    .id(SharedString::from(format!("fields-{}", row.id)))
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap(px(space::XS))
                    .overflow_hidden()
                    .tooltip_text(tooltip)
                    .children(chips.into_iter().take(shown).map(|chip| {
                        div()
                            .min_w_0()
                            .max_w_full()
                            .h(px(metrics::BADGE_HEIGHT))
                            .flex()
                            .items_center()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .px(px(space::SM))
                            .rounded(px(radii::BADGE))
                            .bg(chip_bg)
                            .text_size(px(typography::BADGE))
                            .child(SharedString::from(chip))
                    }))
                    .when(hidden > 0, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .h(px(metrics::BADGE_HEIGHT))
                                .flex()
                                .items_center()
                                .px(px(space::XS))
                                .rounded(px(radii::BADGE))
                                .bg(palette.raised.to_hsla())
                                .text_size(px(typography::BADGE))
                                .text_color(muted.to_hsla())
                                .child(SharedString::from(format!("+{hidden}"))),
                        )
                    })
                    .into_any_element()
            }
        }
        other => text(
            column_value(row, other)
                .map(|v| v.as_text())
                .unwrap_or_default(),
        ),
    }
}

/// Individual chips for the Fields column (`name = value`, `+N`).
fn field_chips(row: &StateRow) -> Vec<String> {
    row.fields
        .iter()
        .flatten()
        .filter_map(format_custom_field_chip)
        .collect()
}

/// SSE status dot (7px); live streams pulse on the shared clock with a fixed-size opacity halo
/// (no per-frame layout offset mutation).
fn sse_dot(id: &str, tone: SseDotTone, palette: &StreamglassPalette) -> AnyElement {
    let color = palette.sse_dot_color(tone).to_hsla();
    let base = div().relative().flex_none().size(px(7.));
    let halo_offset = (SSE_DOT_HALO_SIZE - 7.0) * 0.5;
    match tone {
        SseDotTone::Live => base
            .child(div().absolute().inset_0().rounded_full().bg(color))
            .child(crate::components::motion::pulse(
                div()
                    .absolute()
                    .top(px(-halo_offset))
                    .left(px(-halo_offset))
                    .size(px(SSE_DOT_HALO_SIZE))
                    .rounded_full()
                    .bg(color),
                SharedString::from(format!("sse-{id}")),
                Animation::new(Duration::from_millis(motion::SSE_PULSE_MS)),
                0.25,
                |el, delta| el.opacity(0.45 * (1.0 - delta)),
            ))
            .into_any_element(),
        SseDotTone::Pending | SseDotTone::Done => base
            .rounded_full()
            .border(px(1.5))
            .border_color(color)
            .into_any_element(),
        _ => base.rounded_full().bg(color).into_any_element(),
    }
}

impl Render for TrafficTable {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.resize.is_some() && !cx.has_active_drag() {
            self.finish_resize(cx);
        }
        if self.reorder_target.is_some() && !cx.has_active_drag() {
            self.reorder_target = None;
        }
        let palette = ActiveStreamglassTheme::palette(cx);
        let table_focused = self.focus.is_focused(window);
        let (columns, bulk, has_selection) = {
            let s = self.store.read(cx);
            let width = self.bounds.map(|b| zoom::logical(b.size.width));
            (
                s.column_config(width),
                s.selection.bulk_count(),
                s.selection.focused_id.is_some() || !s.selection.selected_ids.is_empty(),
            )
        };
        let empty_focus_ring = (table_focused && !has_selection).then(|| {
            let color = if window.last_input_was_keyboard() {
                palette.focus_ring()
            } else {
                palette.accent.opacity(0.28)
            };
            div()
                .absolute()
                .top(px(HEADER_HEIGHT))
                .left_0()
                .right_0()
                .bottom_0()
                .border_2()
                .border_color(color.to_hsla())
        });
        if f32::from(self.scroll.0.borrow().base_handle.offset().y) >= -1.0 {
            self.unseen_new_count = 0;
        }
        let bulk_bar = (bulk >= 2).then(|| self.render_bulk_bar(bulk, &palette, cx));
        let content_width = columns.iter().map(|c| self.live_width(c)).sum::<f32>();
        let header = self
            .render_header(&columns, &palette, cx)
            .into_any_element();
        let empty = self.rows.is_empty();
        let count = self.rows.len();
        let jump_pill = (self.unseen_new_count > 0 && !empty).then(|| {
            let label = new_requests_label(self.unseen_new_count);
            let pill_btn = focusable_button(
                div()
                    .id("jump-to-latest")
                    .aria_label(label.clone())
                    .flex_none()
                    .flex()
                    .items_center()
                    .h(px(metrics::CONTROL_SM))
                    .px(px(space::LG))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(palette.accent.to_hsla())
                    .hover(|s| s.bg(palette.primary_hover().to_hsla()))
                    .text_size(px(typography::BADGE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.q_on_accent.to_hsla())
                    .shadow(common::menu_shadow(palette.menu_shadow))
                    .on_click(cx.listener(|this, _, window, cx| this.jump_to_latest(window, cx)))
                    .child(SharedString::from(label)),
                &palette,
            );
            div()
                .absolute()
                .top(px(HEADER_HEIGHT + space::MD))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(fade_in(pill_btn, "jump-to-latest-in", motion::FAST_MS))
        });
        let menu = self.row_menu.as_ref().map(|(menu, position, _)| {
            deferred(
                anchored()
                    .position(*position)
                    .snap_to_window_with_margin(px(metrics::CONTEXT_MENU_VIEWPORT_MARGIN))
                    .child(menu.clone()),
            )
            .with_priority(2)
        });
        let column_menu = self.column_menu.as_ref().map(|(menu, origin, _)| {
            deferred(
                anchored()
                    .position(*origin)
                    .snap_to_window_with_margin(px(metrics::CONTEXT_MENU_VIEWPORT_MARGIN))
                    .child(menu.clone()),
            )
            .with_priority(2)
        });
        // Mounted outside the horizontally scrolling content (see `render_empty`).
        let empty_state = empty.then(|| self.render_empty(&palette, cx));
        let rows_list = (!empty).then(|| {
            let mut list = uniform_list("traffic-rows", count, cx.processor(Self::render_rows))
                .track_scroll(&self.scroll)
                .flex_1()
                .w_full();
            list.style().restrict_scroll_to_axis = Some(true);
            list.into_any_element()
        });
        // Overlay horizontal scrollbar thumb (6px, bottom edge) so the scrollable columns are
        // discoverable; only drawn while the content is wider than the pane.
        let hthumb = {
            let view = f32::from(self.hscroll.bounds().size.width);
            let max = f32::from(self.hscroll.max_offset().x);
            let offset = -f32::from(self.hscroll.offset().x);
            (max > 1.0 && view > 0.0).then(|| {
                let width = (view * view / (view + max)).max(24.0);
                let left = (view - width) * (offset / max).clamp(0.0, 1.0);
                // Thumb geometry comes from screen-pixel scroll metrics.
                div()
                    .absolute()
                    .left(fixed_px(left))
                    .bottom(px(space::XXS))
                    .h(px(6.))
                    .w(fixed_px(width))
                    .rounded_full()
                    .bg(palette.scrollbar_thumb(1).to_hsla())
            })
        };
        let entity = cx.entity();
        div()
            .id("traffic-table")
            .key_context(contexts::TRAFFIC_TABLE)
            .track_focus(&self.focus)
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(metrics::TRAFFIC_MIN_HEIGHT))
            .min_w_0()
            .bg(palette.bg.to_hsla())
            .text_size(px(typography::BASE))
            .on_action(cx.listener(|this, _: &SelectNextRow, _, cx| {
                this.select(
                    SelectionInput::Key {
                        key: NavKey::Down,
                        extend: false,
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &SelectPrevRow, _, cx| {
                this.select(
                    SelectionInput::Key {
                        key: NavKey::Up,
                        extend: false,
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &SelectFirstRow, _, cx| {
                this.select(
                    SelectionInput::Key {
                        key: NavKey::Home,
                        extend: false,
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &SelectLastRow, _, cx| {
                this.select(
                    SelectionInput::Key {
                        key: NavKey::End,
                        extend: false,
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &ExtendSelectionDown, _, cx| {
                this.select(
                    SelectionInput::Key {
                        key: NavKey::Down,
                        extend: true,
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &ExtendSelectionUp, _, cx| {
                this.select(
                    SelectionInput::Key {
                        key: NavKey::Up,
                        extend: true,
                    },
                    cx,
                )
            }))
            .on_action(cx.listener(|this, _: &SelectAllRows, _, cx| {
                this.select(SelectionInput::SelectAll, cx)
            }))
            .on_action(cx.listener(|this, _: &ClearSelection, _, cx| {
                let input = escape_input(&this.store.read(cx).selection);
                this.select(input, cx);
            }))
            .on_action(cx.listener(|this, _: &DeleteSelected, _, cx| this.delete_targets(cx)))
            .on_action(cx.listener(|this, _: &CopyAsCurl, window, cx| {
                let selected = gpui_kit::base::TextSelection::selected_text(window, cx);
                if !selected.trim().is_empty() {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(selected));
                    return;
                }
                this.copy_curl_targets(cx);
            }))
            .on_action(cx.listener(|this, _: &PinSelected, _, cx| this.pin_targets(cx)))
            .on_action(cx.listener(|this, _: &ActivateRow, _, cx| this.activate(cx)))
            .on_action(cx.listener(|this, _: &OpenRowContextMenu, window, cx| {
                this.open_focused_row_menu(window, cx)
            }))
            .on_action(cx.listener(|_, _: &UndoDelete, _, cx| {
                common::undo_delete(cx);
            }))
            .on_action(cx.listener(|_, _: &Undo, _, cx| {
                if !common::undo_delete(cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &MoveColumnLeft, window, cx| {
                this.move_focused_column(-1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveColumnRight, window, cx| {
                this.move_focused_column(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ColumnNarrower, window, cx| {
                this.nudge_focused_column(-(metrics::COLUMN_RESIZE_KEY_STEP as i32), window, cx)
            }))
            .on_action(cx.listener(|this, _: &ColumnWider, window, cx| {
                this.nudge_focused_column(metrics::COLUMN_RESIZE_KEY_STEP as i32, window, cx)
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.focus.focus(window, cx)),
            )
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<ResizeDrag>, _, cx| {
                    let drag = *event.drag(cx);
                    let current_x = zoom::logical(event.event.position.x);
                    let state = this.resize.get_or_insert_with(|| {
                        let (start_x, start_width) = this
                            .resize_anchor
                            .filter(|(col, _, _)| *col == drag.column)
                            .map(|(_, sx, sw)| (sx, sw))
                            .unwrap_or((current_x, drag.start_width));
                        ResizeState {
                            column: drag.column,
                            start_x,
                            start_width,
                            live: start_width.round() as u32,
                        }
                    });
                    let live = drag_width(state.start_width, state.start_x, current_x);
                    if live != state.live {
                        state.live = live;
                        cx.notify();
                    }
                }),
            )
            .on_drop(cx.listener(|this, _: &ResizeDrag, _, cx| this.finish_resize(cx)))
            .child(glass_scope_begin("tbl"))
            .child(
                canvas(
                    move |bounds, _, cx| {
                        entity.update(cx, |this, cx| {
                            if this.bounds.map(|b| b.size) != Some(bounds.size) {
                                cx.notify();
                            }
                            this.bounds = Some(bounds);
                        })
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(crate::overlays::walkthrough::walkthrough_target(
                crate::overlays::walkthrough::targets::TABLE,
            ))
            .child(
                // `relative` wrapper: the empty-state overlay is positioned against the VISIBLE
                // pane (below the 29px header), never against the scrolling content width.
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .id("traffic-hscroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_x_scroll()
                            .track_scroll(&self.hscroll)
                            .restrict_scroll_to_axis()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .h_full()
                                    .min_w_full()
                                    .w(px(content_width))
                                    .child(header)
                                    .children(rows_list),
                            ),
                    )
                    .children(empty_state)
                    .children(empty_focus_ring)
                    .children(hthumb)
                    .children(jump_pill),
            )
            .children(bulk_bar)
            .children(menu)
            .children(column_menu)
            .child(glass_scope_sweep("tbl"))
    }
}

/// Visual selection state of a traffic row: active (table focused), dimmed (table blurred),
/// or unselected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowSelectionTone {
    Unselected,
    Active,
    Inactive,
}

impl RowSelectionTone {
    fn of(selected: bool, table_focused: bool) -> Self {
        if !selected {
            Self::Unselected
        } else if table_focused {
            Self::Active
        } else {
            Self::Inactive
        }
    }
}

/// Most highlights kept at once, whatever the traffic rate.
const FLASH_MAX: usize = 2048;

/// Rows highlighted as new, each for [`motion::ROW_FLASH_MS`] from the moment it was added.
#[derive(Default)]
struct FlashSet {
    order: VecDeque<(Instant, String)>,
    ids: HashSet<String>,
}

impl FlashSet {
    fn flash_for() -> Duration {
        Duration::from_millis(motion::ROW_FLASH_MS)
    }

    fn contains(&self, id: &str) -> bool {
        self.ids.contains(id)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.ids.len()
    }

    /// Highlight `id`; false when it already is. The oldest entry makes room past the cap.
    fn add(&mut self, id: String, now: Instant) -> bool {
        if !self.ids.insert(id.clone()) {
            return false;
        }
        self.order.push_back((now, id));
        while self.order.len() > FLASH_MAX {
            if let Some((_, old)) = self.order.pop_front() {
                self.ids.remove(&old);
            }
        }
        true
    }

    /// Drop highlights that have run their full time; true when any was dropped.
    fn prune(&mut self, now: Instant) -> bool {
        let mut dropped = false;
        while let Some((at, _)) = self.order.front() {
            if now.saturating_duration_since(*at) < Self::flash_for() {
                break;
            }
            if let Some((_, id)) = self.order.pop_front() {
                self.ids.remove(&id);
            }
            dropped = true;
        }
        dropped
    }

    /// How long until the oldest highlight expires; `None` when there are none.
    fn next_expiry(&self, now: Instant) -> Option<Duration> {
        let (at, _) = self.order.front()?;
        let elapsed = now.saturating_duration_since(*at);
        Some(
            Self::flash_for()
                .saturating_sub(elapsed)
                .max(Duration::from_millis(1)),
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn empty_state_density_follows_height() {
        use super::EmptyDensity;
        assert_eq!(EmptyDensity::for_height(400.), EmptyDensity::Full);
        assert_eq!(EmptyDensity::for_height(200.), EmptyDensity::Compact);
        assert_eq!(EmptyDensity::for_height(120.), EmptyDensity::Minimal);
    }

    use super::*;
    use crate::bridge::synthetic_row;

    #[test]
    fn flash_set_expires_each_highlight_on_schedule_and_stays_bounded() {
        let flash_ms = motion::ROW_FLASH_MS;
        let t0 = Instant::now();
        let mut flash = FlashSet::default();
        assert!(flash.next_expiry(t0).is_none());
        assert!(flash.add("a".into(), t0));
        assert!(!flash.add("a".into(), t0), "an id flashes once");
        let later = t0 + Duration::from_millis(300);
        assert!(flash.add("b".into(), later));
        assert_eq!(
            flash.next_expiry(later),
            Some(Duration::from_millis(flash_ms - 300))
        );
        // Not yet expired.
        assert!(!flash.prune(t0 + Duration::from_millis(flash_ms - 1)));
        assert!(flash.contains("a") && flash.contains("b"));
        // `a` expires on its own schedule even though `b` arrived later.
        assert!(flash.prune(t0 + Duration::from_millis(flash_ms)));
        assert!(!flash.contains("a") && flash.contains("b"));
        assert!(flash.prune(t0 + Duration::from_millis(flash_ms + 300)));
        assert_eq!(flash.len(), 0);
        assert!(flash.next_expiry(t0).is_none());

        // Sustained traffic: a new row every 100 ms for a minute never accumulates.
        let mut flash = FlashSet::default();
        let mut peak = 0;
        for n in 0..600u64 {
            let now = t0 + Duration::from_millis(n * 100);
            flash.prune(now);
            flash.add(format!("r{n}"), now);
            peak = peak.max(flash.len());
        }
        assert!(peak <= 5, "peak {peak}");
        // A burst past the cap is trimmed oldest first.
        let mut flash = FlashSet::default();
        for n in 0..(FLASH_MAX + 50) {
            flash.add(format!("b{n}"), t0);
        }
        assert_eq!(flash.len(), FLASH_MAX);
        assert!(!flash.contains("b0") && flash.contains(&format!("b{}", FLASH_MAX + 49)));
    }

    #[test]
    fn scroll_anchor_preserves_viewport_only_when_scrolled_down() {
        assert_eq!(anchor_scroll_delta(0.0, 28.0, Some(0), Some(3)), None);
        assert_eq!(anchor_scroll_delta(-0.5, 28.0, Some(0), Some(3)), None);
        assert_eq!(anchor_scroll_delta(-280.0, 28.0, Some(10), Some(10)), None);
        assert_eq!(
            anchor_scroll_delta(-280.0, 28.0, Some(10), Some(13)),
            Some((-364.0, 3))
        );
        assert_eq!(anchor_scroll_delta(-280.0, 28.0, Some(10), None), None);
        assert_eq!(new_requests_label(1), "1 new request ↑");
        assert_eq!(hidden_right_width(300.0, 0.0), 300.0);
        assert_eq!(hidden_right_width(300.0, -120.0), 180.0);
        assert_eq!(hidden_right_width(0.0, 0.0), 0.0);
        assert_eq!(bulk_bar_density(None), BulkBarDensity::Full);
        assert_eq!(bulk_bar_density(Some(600.0)), BulkBarDensity::Labels);
        assert_eq!(bulk_bar_density(Some(360.0)), BulkBarDensity::Icons);
        assert_eq!(new_requests_label(12), "12 new requests ↑");
    }

    #[test]
    fn visible_field_chips_reserves_overflow_badge() {
        assert_eq!(visible_field_chips(&[], 200.0), (0, 0));
        let chips = vec![
            "env=prod".to_string(),
            "user=12345".to_string(),
            "region=ap-southeast-1".to_string(),
        ];
        assert_eq!(visible_field_chips(&chips, 400.0), (3, 0));
        assert_eq!(visible_field_chips(&chips, 160.0), (1, 2));
        // Always keeps at least the first chip (which truncates with an ellipsis).
        assert_eq!(visible_field_chips(&chips, 40.0), (1, 2));
    }

    #[test]
    fn curl_quotes_and_omits_default_get() {
        assert_eq!(
            build_curl("get", "https://api.example.test/v1?a=1", &[], None),
            "curl \\\n  'https://api.example.test/v1?a=1'"
        );
        let cmd = build_curl(
            "POST",
            "https://api.example.test/it's",
            &[("Content-Type".into(), "application/json".into())],
            Some("{\"q\":\"o'k\"}"),
        );
        assert_eq!(
            cmd,
            "curl \\\n  -X 'POST' \\\n  'https://api.example.test/it'\\''s' \\\n  -H 'Content-Type: application/json' \\\n  --data-raw '{\"q\":\"o'\\''k\"}'"
        );
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn curl_fallback_quotes_method_and_never_reads_files() {
        let cmd = build_curl(
            "GET;rm -rf ~",
            "https://api.example.test/v1",
            &[
                ("X-Note".into(), "a'b\nc".into()),
                ("@/etc/hosts".into(), "x".into()),
            ],
            Some("@.ssh/id_rsa"),
        );
        assert!(cmd.contains("-X 'GET;RM -RF ~'"), "{cmd}");
        assert!(cmd.contains("-H 'X-Note: a'\\''b\nc'"), "{cmd}");
        assert!(!cmd.contains("/etc/hosts"), "{cmd}");
        assert!(cmd.ends_with("--data-raw '@.ssh/id_rsa'"), "{cmd}");
        assert!(build_curl("GET", "-o/tmp/x", &[], None).contains("--url '-o/tmp/x'"));
    }

    #[test]
    fn curl_joins_multiple_commands() {
        let joined = join_curl_commands(&["curl 'a'\n".into(), "curl 'b'".into()]);
        assert_eq!(joined, "curl 'a'\n\ncurl 'b'");
        assert_eq!(curl_toast(1), "Copied cURL command");
        assert_eq!(curl_toast(3), "Copied 3 cURL commands");
    }

    #[test]
    fn column_sizing_clamps_and_resets() {
        assert_eq!(drag_width(104., 200., 260.), 164);
        assert_eq!(drag_width(104., 200., 0.), metrics::COLUMN_WIDTH_MIN);
        assert_eq!(drag_width(800., 0., 400.), metrics::COLUMN_WIDTH_MAX);

        let mut store = AppStore::default();
        assert_eq!(store.prefs.columns, ColumnId::DEFAULT_VISIBLE.to_vec());
        assert_eq!(store.nudge_column(ColumnId::Method, 10), 114);
        assert_eq!(
            store.resize_column(ColumnId::Time, 5.),
            metrics::COLUMN_WIDTH_MIN
        );
        store.reset_column(ColumnId::Method);
        let method = store
            .column_config(Some(1200.))
            .into_iter()
            .find(|c| c.id == ColumnId::Method)
            .unwrap();
        assert_eq!(method.width, 104.);
        let request = store
            .column_config(Some(400.))
            .into_iter()
            .find(|c| c.id == ColumnId::Request)
            .unwrap();
        assert_eq!(
            request.width,
            metrics::REQUEST_COLUMN_MIN,
            "flexible column keeps its 320px minimum"
        );
        let total = table_content_width(&store.column_config(Some(400.)));
        assert!(total > 400.);
    }

    #[test]
    fn column_reorder_and_chooser() {
        let mut store = AppStore::default();
        let cols = store.prefs.columns.clone();
        assert!(drop_after(&cols, ColumnId::Method, ColumnId::Time));
        assert!(!drop_after(&cols, ColumnId::Fields, ColumnId::Request));
        assert!(store.move_column(
            ColumnId::Method,
            ColumnId::Time,
            drop_after(&cols, ColumnId::Method, ColumnId::Time)
        ));
        assert_eq!(
            &store.prefs.columns[..4],
            &[
                ColumnId::Request,
                ColumnId::Status,
                ColumnId::Time,
                ColumnId::Method
            ]
        );
        assert!(store.move_column_by(ColumnId::Method, -1));
        assert_eq!(
            &store.prefs.columns[..4],
            &[
                ColumnId::Request,
                ColumnId::Status,
                ColumnId::Method,
                ColumnId::Time
            ]
        );
        assert!(
            !store.move_column_by(ColumnId::Request, -1),
            "first column cannot move left"
        );

        let choices = column_choices(&store.prefs.columns);
        assert_eq!(choices.len(), ColumnId::ALL.len());
        assert!(
            choices.contains(&(ColumnId::Status, true))
                && choices.contains(&(ColumnId::Duration, false))
                && choices.contains(&(ColumnId::Ssl, true))
        );
        assert_eq!(sort_glyph(None), "↕");
    }

    #[test]
    fn multi_select_helpers() {
        let ordered: Vec<String> = ["a", "b", "c", "d"].map(String::from).to_vec();
        let mut sel = TableSelection::default();
        let none = Modifiers::default();
        let shift = Modifiers {
            shift: true,
            ..Default::default()
        };
        let cmd = Modifiers {
            platform: true,
            ..Default::default()
        };

        sel.apply(&ordered, click_input("b".into(), none));
        sel.apply(&ordered, click_input("d".into(), shift));
        assert_eq!(sel.bulk_count(), 3);
        assert_eq!(sel.targets(&ordered), ["b", "c", "d"]);
        sel.apply(&ordered, click_input("c".into(), cmd));
        assert_eq!(sel.targets(&ordered), ["b", "d"]);

        assert_eq!(
            context_menu_input(&sel, "b"),
            None,
            "right-click inside a multi-selection keeps it"
        );
        assert_eq!(
            context_menu_input(&sel, "a"),
            Some(SelectionInput::Only("a".into()))
        );
        assert_eq!(escape_input(&sel), SelectionInput::ClearMulti);
        sel.apply(&ordered, SelectionInput::ClearMulti);
        assert_eq!(escape_input(&sel), SelectionInput::None);

        sel.apply(&ordered, SelectionInput::SelectAll);
        assert_eq!(sel.bulk_count(), 4);
        sel.apply(&ordered, SelectionInput::Only("a".into()));
        sel.apply(
            &ordered,
            SelectionInput::Key {
                key: NavKey::Down,
                extend: true,
            },
        );
        sel.apply(
            &ordered,
            SelectionInput::Key {
                key: NavKey::Down,
                extend: true,
            },
        );
        assert_eq!(sel.targets(&ordered), ["a", "b", "c"]);
    }

    #[test]
    fn rows_stripe_from_the_end() {
        assert!(!row_alt(3, 4));
        assert!(row_alt(2, 4));
        assert!(!row_alt(4, 5) && row_alt(3, 5));
    }

    #[test]
    fn request_cell_and_markers() {
        let mut row = synthetic_row("a", "GET", "https://api.example.test/v1/items?x=1", 1.0);
        assert_eq!(
            request_cell_text(&row),
            ("/v1/items?x=1".into(), "api.example.test".into())
        );
        assert_eq!(request_markers(&row), "");
        row.annotation = Some(streamglass_core::CaptureAnnotation {
            note: "check".into(),
            color: "blue".into(),
        });
        assert_eq!(request_markers(&row), " · Note");
        let mut tunnel = synthetic_row("t", "CONNECT", "api.example.test:443", 1.0);
        tunnel.kind = "tunnel".into();
        tunnel.host = Some("api.example.test".into());
        tunnel.port = Some(443);
        assert_eq!(
            request_cell_text(&tunnel),
            ("api.example.test:443".into(), "HTTPS connection".into())
        );
        assert!(!row_decrypted(&tunnel) && row_decrypted(&row));
    }

    #[test]
    fn sse_tones_follow_stream_status() {
        assert_eq!(sse_tone(Some(SseStatus::Streaming)), SseDotTone::Live);
        assert_eq!(sse_tone(None), SseDotTone::Pending);
        assert_eq!(sse_tone(Some(SseStatus::ServerClosed)), SseDotTone::Done);
        assert_eq!(sse_tone(Some(SseStatus::StreamReset)), SseDotTone::Warn);
        assert_eq!(sse_tone(Some(SseStatus::Error)), SseDotTone::Bad);
    }

    #[test]
    fn copy_url_payload_joins_lines_and_pluralizes_toast() {
        let one = vec!["https://example.test/a".to_string()];
        assert_eq!(
            copy_url_payload(&one),
            (
                "https://example.test/a".to_string(),
                "Copied URL".to_string()
            )
        );
        let two = vec![
            "https://example.test/a".to_string(),
            "https://example.test/b".to_string(),
        ];
        let (text, toast) = copy_url_payload(&two);
        assert_eq!(text, "https://example.test/a\nhttps://example.test/b");
        assert_eq!(toast, "Copied 2 URLs");
    }

    #[test]
    fn cell_padding_shrinks_for_narrow_columns() {
        assert_eq!(cell_pad(48.0), space::MD);
        assert_eq!(cell_pad(120.0), space::LG);
    }

    #[test]
    fn row_selection_tone_dims_only_selected_rows_without_focus() {
        assert_eq!(
            RowSelectionTone::of(false, true),
            RowSelectionTone::Unselected
        );
        assert_eq!(
            RowSelectionTone::of(false, false),
            RowSelectionTone::Unselected
        );
        assert_eq!(RowSelectionTone::of(true, true), RowSelectionTone::Active);
        assert_eq!(
            RowSelectionTone::of(true, false),
            RowSelectionTone::Inactive
        );
    }

    #[test]
    fn empty_state_stays_settled_on_background_refresh_and_shows_inline_indicator_on_slow_change() {
        use crate::bridge::{SearchResponse, shared_rows};

        // Empty store, no filters -> Ready with Connect a device button.
        let mut store = AppStore::default();
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::Ready,
                show_searching: false,
                can_clear: false,
                can_connect_device: true,
            }
        );

        // Another app holds the port: say so instead of asking for a device.
        store.connected = true;
        std::sync::Arc::make_mut(&mut store.snapshot.settings).proxy_error = "taken".into();
        std::sync::Arc::make_mut(&mut store.snapshot.settings).proxy_running = false;
        let blocked = EmptyTableState::from_store(&store);
        assert_eq!(blocked.kind, EmptyStateKind::PortUnavailable);
        assert!(!blocked.can_connect_device && !blocked.can_clear);
        std::sync::Arc::make_mut(&mut store.snapshot.settings)
            .proxy_error
            .clear();

        // Add records, start a brand-new query before first result arrives -> Pending.
        let mut snap = store.snapshot.clone();
        snap.records = shared_rows([synthetic_row("r1", "GET", "https://api.example.com/a", 1.0)]);
        store.apply_snapshot(snap);
        store.filters.search.text = "missing".into();
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::Pending,
                show_searching: false,
                can_clear: false,
                can_connect_device: false,
            }
        );

        // If the initial search exceeds the delay, show quiet indicator in Pending.
        store.filters.search.searching = true;
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::Pending,
                show_searching: true,
                can_clear: false,
                can_connect_device: false,
            }
        );

        // Once settled with 0 matches -> NoMatches, Clear filters shown, no searching indicator.
        let req = store.filters.search.request();
        store.filters.search.apply_result(
            req,
            Ok(SearchResponse {
                ids: Vec::new(),
                warning: None,
            }),
        );
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::NoMatches,
                show_searching: false,
                can_clear: true,
                can_connect_device: false,
            }
        );

        // Even if `searching` were flipped while settled for the same query, it stays suppressed.
        store.filters.search.searching = true;
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::NoMatches,
                show_searching: false,
                can_clear: true,
                can_connect_device: false,
            }
        );
        store.filters.search.searching = false;

        // User edits query to "missing2": keeps NoMatches + Clear filters (no full swap).
        store.filters.search.text = "missing2".into();
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::NoMatches,
                show_searching: false,
                can_clear: true,
                can_connect_device: false,
            }
        );

        // After delay elapses on the new query, quiet inline searching indicator turns on inside
        // the same NoMatches layout without dropping Clear filters.
        store.filters.search.searching = true;
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::NoMatches,
                show_searching: true,
                can_clear: true,
                can_connect_device: false,
            }
        );

        // Search error switches to SearchUnavailable.
        let req2 = store.filters.search.request();
        store
            .filters
            .search
            .apply_result(req2, Err("engine offline".into()));
        assert_eq!(
            EmptyTableState::from_store(&store),
            EmptyTableState {
                kind: EmptyStateKind::SearchUnavailable,
                show_searching: false,
                can_clear: false,
                can_connect_device: false,
            }
        );
    }
}
