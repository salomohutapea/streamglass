//! Shared building blocks for the utility windows and overlays: window header, h3 section
//! headings, muted/error text, labelled fields, cards, chips, kbd and text-input factories.
//!
//! Every helper takes the active [`StreamglassPalette`] so the same tokens as the Electron
//! renderer (`style.css`, `lab.css`, `aux-window.css`) are used in both themes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::InputState;
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, DispatchPhase, Div, ElementId,
    Entity, FontWeight, IntoElement, ParentElement as _, ScrollEvent, ScrollHandle, SharedString,
    Stateful, Styled as _, Window, canvas, div, point,
};

use crate::bridge::{BridgeResult, UiBackendBridge};
use crate::components::{primitives, window_header};
use crate::theme::{ActiveStreamglassTheme, StreamglassPalette, radii, space, typography};

// The shared primitives live in `crate::components`; they are re-exported here so every existing
// `ui::…` caller keeps compiling with the same signatures.
pub use crate::components::dialog::{
    DialogFooter, DialogFrame, DialogHeader, WindowFooter, cancel_button, close_button,
    close_current_window, close_window, confirm_in_window, dialog_backdrop, done_button,
    primary_button,
};
pub use crate::components::hover_button::{HoverExpandTracker, expand_icon_button};
pub use crate::components::primitives::{
    DisclosureHeader, badge, banner, callout, card, chip, code, disclosure_header, divider,
    empty_state, field, focusable_button, focusable_button_inset, h2, h3, icon, icon_button, kbd,
    muted, pill, section_heading, strong,
};
pub use crate::components::splitter::{Splitter, SplitterAxis, SplitterState};
pub use crate::components::window_header::{
    WindowDragState, aux_window_header_with_right, prevent_window_drag, window_drag_bar,
    window_drag_root, window_header_frame,
};

/// The active palette.
#[must_use]
pub fn palette(cx: &App) -> StreamglassPalette {
    ActiveStreamglassTheme::palette(cx)
}

/// Mono font family of the active theme.
#[must_use]
pub fn mono(cx: &App) -> SharedString {
    primitives::mono_font(cx)
}

/// `.window-header`: 46px drag region (drag + double-click zoom over the whole strip) with the
/// macOS traffic-light inset and a 14px/600 title.
#[must_use]
pub fn window_header(title: impl Into<SharedString>, p: &StreamglassPalette) -> Stateful<Div> {
    window_header::aux_window_header(title, p)
}

/// Plain text container element.
#[must_use]
pub fn text(text: impl Into<SharedString>) -> Div {
    div().child(text.into())
}

/// `.error-text` in `--danger` (`role=alert`).
#[must_use]
pub fn error_text(text: impl Into<SharedString>, p: &StreamglassPalette) -> Div {
    div()
        .text_size(px(11.5))
        .text_color(p.danger.to_hsla())
        .child(text.into())
}

/// Status/notice line.
#[must_use]
pub fn notice_text(text: impl Into<SharedString>, p: &StreamglassPalette) -> Div {
    div()
        .text_size(px(11.5))
        .text_color(p.text_secondary.to_hsla())
        .child(text.into())
}

/// `.lab-grid`: two-column responsive form grid.
#[must_use]
pub fn grid(children: Vec<AnyElement>) -> Div {
    let mut rows = div().flex().flex_col().gap(px(space::MD));
    let mut iter = children.into_iter().peekable();
    while iter.peek().is_some() {
        let mut row = div().flex().gap(px(space::LG));
        for _ in 0..2 {
            if let Some(child) = iter.next() {
                row = row.child(div().flex_1().min_w(px(0.0)).child(child));
            }
        }
        rows = rows.child(row);
    }
    rows
}

/// `.setting-summary`: icon glyph + bold title + paragraph.
#[must_use]
pub fn setting_summary(
    glyph: &'static str,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .gap(px(space::LG))
        .items_start()
        .child(
            div()
                .text_size(px(16.0))
                .text_color(p.accent.to_hsla())
                .child(glyph),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(strong(title))
                .child(muted(body, p)),
        )
}

/// `.setting-summary` with a crisp Lucide vector icon.
#[must_use]
pub fn setting_summary_icon(
    glyph: IconName,
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .gap(px(space::LG))
        .items_start()
        .child(
            div()
                .pt(px(space::XXS))
                .flex_none()
                .child(icon(glyph, 16.0, p.accent)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(strong(title))
                .child(muted(body, p)),
        )
}

// ---------------------------------------------------------------------------
// Form layout (Settings): aligned label column, grouped rows, switches, inline status
// ---------------------------------------------------------------------------

/// Width of the label column shared by every [`form_row`], so controls line up on one edge.
pub const FORM_LABEL_WIDTH: f32 = 168.0;

/// Pane heading: a 14px/600 title with a muted one-line description underneath.
#[must_use]
pub fn pane_title(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(space::XS))
        .pb(px(space::XS))
        .child(
            div()
                .text_size(px(typography::H2))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(muted(description, p))
}

/// Small uppercase-free group label above a [`form_group`] (12px/600, secondary).
#[must_use]
pub fn group_label(title: impl Into<SharedString>, p: &StreamglassPalette) -> Div {
    div()
        .mt(px(space::MD))
        .text_size(px(typography::BASE))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_secondary.to_hsla())
        .child(title.into())
}

/// A bordered, rounded group whose rows are separated by hairlines (macOS "inset grouped" list).
#[must_use]
pub fn form_group(rows: Vec<AnyElement>, p: &StreamglassPalette) -> Div {
    let mut group = div()
        .flex()
        .flex_col()
        .rounded(px(radii::CALLOUT))
        .border_1()
        .border_color(p.line.to_hsla())
        .bg(p.input.to_hsla())
        .overflow_hidden();
    for (index, row) in rows.into_iter().enumerate() {
        group = group.child(
            div()
                .when(index > 0, |d| {
                    d.border_t_1().border_color(p.line_subtle.to_hsla())
                })
                .child(row),
        );
    }
    group
}

fn form_row_with(
    align_top: bool,
    label: SharedString,
    hint: Option<SharedString>,
    control: impl IntoElement,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .gap(px(space::XL))
        .px(px(space::LG))
        .py(px(space::LG))
        .when(align_top, |d| d.items_start())
        .when(!align_top, |d| d.items_center())
        .child(
            div()
                .w(px(FORM_LABEL_WIDTH))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                // Optical correction: centres a 12px label on the first line of a 28px control.
                .when(align_top, |d| d.pt(px(space::SM)))
                .child(div().text_size(px(typography::BASE)).child(label))
                .children(hint.map(|h| muted(h, p))),
        )
        .child(div().flex_1().min_w(px(0.0)).child(control))
}

/// `label (+ hint) | control` row for single-line controls (vertically centred).
#[must_use]
pub fn form_row(
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    control: impl IntoElement,
    p: &StreamglassPalette,
) -> Div {
    form_row_with(false, label.into(), hint, control, p)
}

/// [`form_row`] for tall controls (text areas, lists, button groups): the label sits at the top.
#[must_use]
pub fn form_row_top(
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    control: impl IntoElement,
    p: &StreamglassPalette,
) -> Div {
    form_row_with(true, label.into(), hint, control, p)
}

/// `title + description | switch` row. The switch carries the accessible name.
#[must_use]
pub fn toggle_row(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    checked: bool,
    on_change: impl Fn(&bool, &mut Window, &mut App) + 'static,
    p: &StreamglassPalette,
) -> Div {
    let label: SharedString = label.into();
    div()
        .flex()
        .items_center()
        .gap(px(space::XL))
        .px(px(space::LG))
        .py(px(space::LG))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(div().text_size(px(typography::BASE)).child(label.clone()))
                .children(hint.map(|h| muted(h, p))),
        )
        .child(
            Switch::new(id)
                .checked(checked)
                .small()
                .accessibility_label(label)
                .on_change(on_change),
        )
}

/// `title + description | action` row: the action (a button) sits on the right.
#[must_use]
pub fn action_row(
    label: impl Into<SharedString>,
    hint: Option<SharedString>,
    action: impl IntoElement,
    p: &StreamglassPalette,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap(px(space::XL))
        .px(px(space::LG))
        .py(px(space::LG))
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .flex_col()
                .gap(px(space::XXS))
                .child(div().text_size(px(typography::BASE)).child(label.into()))
                .children(hint.map(|h| muted(h, p))),
        )
        .child(div().flex_none().child(action))
}

fn status_line(
    glyph: IconName,
    tone: crate::theme::Color,
    text: impl Into<SharedString>,
    text_color: crate::theme::Color,
) -> Div {
    div()
        .flex()
        .items_start()
        .gap(px(space::SM))
        .text_size(px(11.5))
        .text_color(text_color.to_hsla())
        .child(div().pt(px(1.0)).flex_none().child(icon(glyph, 12.0, tone)))
        .child(div().flex_1().min_w(px(0.0)).child(text.into()))
}

/// Error line with a leading alert glyph (`role=alert`).
#[must_use]
pub fn inline_error(text: impl Into<SharedString>, p: &StreamglassPalette) -> Div {
    status_line(IconName::CircleAlert, p.danger, text, p.danger)
}

/// Success line with a leading check glyph.
#[must_use]
pub fn inline_success(text: impl Into<SharedString>, p: &StreamglassPalette) -> Div {
    status_line(IconName::CircleCheck, p.q_ok, text, p.text_secondary)
}

/// Neutral status line with a leading info glyph.
#[must_use]
pub fn inline_notice(text: impl Into<SharedString>, p: &StreamglassPalette) -> Div {
    status_line(IconName::Info, p.accent, text, p.text_secondary)
}

/// Write text to the clipboard and confirm with the shared "Copied…" toast.
pub fn copy_with_toast(text: impl Into<String>, message: &'static str, cx: &mut App) {
    copy_text(text, cx);
    let store = crate::store(cx);
    store.update(cx, |s, cx| {
        s.push_toast(crate::bridge::Toast::new(message), None);
        cx.notify();
    });
}

/// Single-line text input state.
pub fn input<V: 'static>(
    window: &mut Window,
    cx: &mut Context<V>,
    placeholder: impl Into<SharedString>,
    value: impl Into<SharedString>,
) -> Entity<InputState> {
    let placeholder = placeholder.into();
    let value = value.into();
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(value)
    })
}

/// Read an input's current text.
#[must_use]
pub fn value_of(state: &Entity<InputState>, cx: &App) -> String {
    state.read(cx).value().to_string()
}

/// Replace an input's text.
pub fn set_input(
    state: &Entity<InputState>,
    value: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) {
    let value: SharedString = value.into();
    state.update(cx, |s, cx| s.set_value(value, window, cx));
}

/// Parse "Name: value" lines into header pairs (blank lines skipped, first ':' splits).
#[must_use]
pub fn parse_header_lines(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            let (name, value) = line.split_once(':').unwrap_or((line, ""));
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Inverse of [`parse_header_lines`].
#[must_use]
pub fn header_lines(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Standard (RFC 4648) base64 without line breaks; `streamglass-ui` has no base64 dependency.
#[must_use]
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Case-insensitive "every word matches one of the texts" (`list-search.mjs` `matchesListSearch`).
#[must_use]
pub fn matches_list_search(query: &str, texts: &[&str]) -> bool {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return true;
    }
    let hay: Vec<String> = texts.iter().map(|t| t.to_lowercase()).collect();
    words
        .iter()
        .all(|w| hay.iter().any(|h| h.contains(w.as_str())))
}

/// Byte size label ("1.2 MB").
#[must_use]
pub fn format_bytes(bytes: usize) -> String {
    let b = bytes as f64;
    if b < 1024.0 {
        format!("{bytes} B")
    } else if b < 1024.0 * 1024.0 {
        format!("{:.1} KB", b / 1024.0)
    } else {
        format!("{:.1} MB", b / 1024.0 / 1024.0)
    }
}

/// A fresh random-ish id for new rules (time + counter; the engine re-validates uniqueness).
#[must_use]
pub fn fresh_id(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{t:x}-{n:x}")
}

/// Run a (possibly blocking) bridge call on the background executor and fold the result back
/// into the view on the foreground.
pub fn spawn_bridge<V: 'static, T: Send + 'static>(
    cx: &mut Context<V>,
    op: impl FnOnce(&dyn UiBackendBridge) -> BridgeResult<T> + Send + 'static,
    done: impl FnOnce(&mut V, Result<T, String>, &mut Context<V>) + 'static,
) {
    spawn_bridge_typed(cx, op, |view, result, cx| {
        done(view, result.map_err(|e| e.to_string()), cx)
    });
}

/// [`spawn_bridge`] that keeps the [`crate::bridge::BridgeError`] kind, for callers that treat
/// some failures (for example a missing permission) differently from an error banner.
pub fn spawn_bridge_typed<V: 'static, T: Send + 'static>(
    cx: &mut Context<V>,
    op: impl FnOnce(&dyn UiBackendBridge) -> BridgeResult<T> + Send + 'static,
    done: impl FnOnce(&mut V, BridgeResult<T>, &mut Context<V>) + 'static,
) {
    let bridge = crate::bridge(cx);
    let task = cx
        .background_executor()
        .spawn(async move { op(bridge.as_ref()) });
    cx.spawn(async move |this, cx| {
        let result = task.await;
        let _ = this.update(cx, |view, cx| {
            done(view, result, cx);
            cx.notify();
        });
    })
    .detach();
}

/// Write text to the clipboard.
pub fn copy_text(text: impl Into<String>, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
}

/// Decide whether an inner scrollable container should consume a vertical wheel event (`Some(next_y)`)
/// or let it bubble to the enclosing scroll view (`None`) because it doesn't overflow or is already
/// at the top/bottom edge in the requested scroll direction.
#[must_use]
pub fn nested_scroll_consume(scroll_y: f32, max_offset_y: f32, delta_y: f32) -> Option<f32> {
    if max_offset_y <= 0.5 || delta_y.abs() <= f32::EPSILON {
        return None;
    }
    let scrolling_up = delta_y > 0.0;
    let scrolling_down = delta_y < 0.0;
    let can_scroll_up = scroll_y < -0.5;
    let can_scroll_down = scroll_y > -max_offset_y + 0.5;
    if (scrolling_up && can_scroll_up) || (scrolling_down && can_scroll_down) {
        Some((scroll_y + delta_y).clamp(-max_offset_y, 0.0))
    } else {
        None
    }
}

/// Wrap an inner vertically scrollable element (which must call `.track_scroll(&scroll)`) so wheel
/// events scroll the inner list first without moving the enclosing page, and chain to the enclosing
/// page only once the inner list hits its top or bottom bound.
pub fn nested_scroll_box(scroll: ScrollHandle, content: impl IntoElement) -> Div {
    let overlay = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let scroll = scroll.clone();
            window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                    return;
                }
                let delta = event.delta.pixel_delta(window.line_height());
                let dx = f32::from(delta.x);
                let dy = f32::from(delta.y);
                if dy.abs() < dx.abs() {
                    return;
                }
                let cur = scroll.offset();
                let max_y = f32::from(scroll.max_offset().y).max(0.0);
                if let Some(next_y) = nested_scroll_consume(f32::from(cur.y), max_y, dy) {
                    scroll.set_offset(point(cur.x, gpui_kit::px(next_y)));
                    window.refresh();
                    cx.stop_propagation();
                }
            });
        },
    )
    .absolute()
    .size_full();
    div().relative().child(overlay).child(content)
}

/// Resolve the next index in a linear navigation list or segmented group for arrow / Home / End
/// keys. Returns `None` when the key is unrelated or the selection does not move.
#[must_use]
pub fn nav_step_index(current: usize, count: usize, key: &str) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let last = count - 1;
    let next = match key {
        "up" | "left" => current.saturating_sub(1),
        "down" | "right" => (current + 1).min(last),
        "home" => 0,
        "end" => last,
        _ => return None,
    };
    (next != current).then_some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nav_step_index_moves_and_clamps() {
        assert_eq!(nav_step_index(0, 0, "down"), None);
        assert_eq!(nav_step_index(0, 4, "up"), None);
        assert_eq!(nav_step_index(0, 4, "left"), None);
        assert_eq!(nav_step_index(0, 4, "down"), Some(1));
        assert_eq!(nav_step_index(1, 4, "right"), Some(2));
        assert_eq!(nav_step_index(2, 4, "up"), Some(1));
        assert_eq!(nav_step_index(3, 4, "down"), None);
        assert_eq!(nav_step_index(3, 4, "home"), Some(0));
        assert_eq!(nav_step_index(0, 4, "end"), Some(3));
        assert_eq!(nav_step_index(1, 4, "enter"), None);
    }

    #[test]
    fn nested_scroll_consumes_until_bounds_then_chains() {
        // Non-overflowing container lets outer page scroll immediately.
        assert_eq!(nested_scroll_consume(0.0, 0.0, -24.0), None);
        // At top: scrolling up chains to outer page, scrolling down consumes locally.
        assert_eq!(nested_scroll_consume(0.0, 200.0, 24.0), None);
        assert_eq!(nested_scroll_consume(0.0, 200.0, -24.0), Some(-24.0));
        // Mid-scroll: both directions stay inside the inner list.
        assert_eq!(nested_scroll_consume(-80.0, 200.0, -30.0), Some(-110.0));
        assert_eq!(nested_scroll_consume(-80.0, 200.0, 30.0), Some(-50.0));
        // Reaching bottom clamps cleanly, then next downward event chains out.
        assert_eq!(nested_scroll_consume(-190.0, 200.0, -30.0), Some(-200.0));
        assert_eq!(nested_scroll_consume(-200.0, 200.0, -30.0), None);
        // Reversing upward from bottom scrolls inner list first.
        assert_eq!(nested_scroll_consume(-200.0, 200.0, 25.0), Some(-175.0));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(input.as_bytes()), expected);
        }
    }

    #[test]
    fn header_lines_round_trip() {
        let parsed = parse_header_lines("Content-Type: application/json\n\n x-a :1:2 \nbad");
        assert_eq!(
            parsed,
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("x-a".into(), "1:2".into()),
                ("bad".into(), String::new()),
            ]
        );
        assert_eq!(parse_header_lines(&header_lines(&parsed)), parsed);
    }

    #[test]
    fn list_search_matches_all_words() {
        assert!(matches_list_search(
            "throttle",
            &["Network Conditioner", "Traffic", "throttle latency"]
        ));
        assert!(matches_list_search("map loc", &["Map Local"]));
        assert!(!matches_list_search("map zzz", &["Map Local"]));
        assert!(matches_list_search("  ", &["x"]));
    }
}
