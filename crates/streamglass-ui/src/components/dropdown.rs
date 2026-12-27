//! Thin styled wrappers over `gpui-component`'s floating pickers so every dropdown in Streamglass
//! matches the app theme and keyboard behavior:
//!
//! - **Choose one**: [`select_state`] + [`select_field`] over `Select` (with optional search and
//!   fixed menu width).
//! - **Type or pick**: [`combo_input`] over `Input::list`, plus [`method_list_state`] /
//!   [`method_input`] for HTTP method fields (shows `"* (any)"`, stores `"*"`).
//! - **Action menu**: [`menu_button`] styled to chain with `Button::dropdown_menu(...)` (or use
//!   `Button::new(id).small().dropdown_menu(...)` directly).
//!
//! Library notes (`gpui-component 0.12.0`):
//! - Popover surfaces read `theme.colors.popover` (mapped to `palette.raised` in `theme.rs`).
//! - `popover_style` draws a hairline ring using `foreground.alpha(0.1)` rather than `border`.
//! - Opening animation is fixed at 8px / 150ms; Home/End and type-to-jump are not built in.

use crate::zoom::px;
use gpui_kit::assets::IconName;
use gpui_kit::component::IndexPath;
use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::list::{ListDelegate, ListItem, ListState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::select::{SearchableVec, Select, SelectDelegate, SelectItem, SelectState};
use gpui_kit::{
    Anchor, App, AppContext as _, Context, ElementId, Entity, ParentElement as _, SharedString,
    Styled as _, Task, Window, div,
};

use crate::theme::{StreamglassPalette, typography};

/// Stored value matching any HTTP method.
pub const METHOD_ANY_VALUE: &str = "*";
/// Display label for [`METHOD_ANY_VALUE`].
pub const METHOD_ANY_LABEL: &str = "* (any)";

/// Standard HTTP method suggestions as `(display_label, stored_value)`.
pub const METHOD_CHOICES: &[(&str, &str)] = &[
    (METHOD_ANY_LABEL, METHOD_ANY_VALUE),
    ("GET", "GET"),
    ("POST", "POST"),
    ("PUT", "PUT"),
    ("PATCH", "PATCH"),
    ("DELETE", "DELETE"),
    ("HEAD", "HEAD"),
    ("OPTIONS", "OPTIONS"),
];

/// Map a stored method value (`"*"`, `""`, or `"GET"`...) to its display label.
#[must_use]
pub fn method_label(stored: &str) -> SharedString {
    let trimmed = stored.trim();
    if trimmed.is_empty() || trimmed == METHOD_ANY_VALUE {
        METHOD_ANY_LABEL.into()
    } else {
        trimmed.to_string().into()
    }
}

/// Map a displayed method label (e.g. `"* (any)"`) or typed text back to the stored value.
#[must_use]
pub fn method_value_from_label(label: &str) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty()
        || trimmed == METHOD_ANY_VALUE
        || trimmed.eq_ignore_ascii_case(METHOD_ANY_LABEL)
        || trimmed.eq_ignore_ascii_case("any")
    {
        METHOD_ANY_VALUE.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Match rule for filtering HTTP method suggestions while typing.
#[must_use]
pub fn method_matches(query: &str, label: &str, value: &str) -> bool {
    let q = query.trim().to_ascii_lowercase();
    // A complete method is a choice already made, so offer all of them.
    let complete = METHOD_CHOICES
        .iter()
        .any(|(_, v)| v.eq_ignore_ascii_case(&q));
    if q.is_empty() || complete {
        return true;
    }
    label.to_ascii_lowercase().contains(&q) || value.to_ascii_lowercase().contains(&q)
}

/// Simple `(label, value)` item for [`select_state`] with `SearchableVec<SelectOption>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectOption {
    pub label: SharedString,
    pub value: String,
}

impl SelectOption {
    /// Create a new option with a display label and stored value.
    #[must_use]
    pub fn new(label: impl Into<SharedString>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
        }
    }
}

impl SelectItem for SelectOption {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.value
    }
}

/// Build a [`SelectState`] backed by [`SearchableVec<SelectOption>`].
pub fn select_state(
    options: Vec<SelectOption>,
    selected: Option<IndexPath>,
    searchable: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SelectState<SearchableVec<SelectOption>>> {
    cx.new(|cx| {
        SelectState::new(SearchableVec::new(options), selected, window, cx).searchable(searchable)
    })
}

/// Bordered text field with the palette's field fill.
///
/// In dark mode gpui-component fills fields with 30% of their border color. Our border
/// (`control_border`) is light enough to be seen, so that fill turns gray and an editable field
/// looks disabled. Set the fill explicitly; leave it out only for a field that is disabled.
#[must_use]
pub fn text_field(input: &Entity<InputState>, palette: &StreamglassPalette) -> Input {
    Input::new(input).bg(palette.input.to_hsla())
}

/// Styled small `Select` with optional fixed menu width and sensible max height. Same fill as
/// [`text_field`].
#[must_use]
pub fn select_field<D>(
    id: impl Into<ElementId>,
    state: &Entity<SelectState<D>>,
    placeholder: impl Into<SharedString>,
    menu_width: Option<f32>,
    palette: &StreamglassPalette,
) -> Select<D>
where
    D: SelectDelegate + 'static,
    <D::Item as SelectItem>::Value: PartialEq + Clone,
{
    let mut select = Select::new(state)
        .id(id)
        .small()
        .placeholder(placeholder)
        .bg(palette.input.to_hsla())
        .menu_max_h(px(260.0));
    if let Some(width) = menu_width {
        select = select.menu_width(px(width));
    }
    select
}

/// [`ListDelegate`] powering the type-or-pick HTTP method field (`Input::list`).
pub struct MethodListDelegate {
    input: Entity<InputState>,
    filtered: Vec<(&'static str, &'static str)>,
    selected: Option<IndexPath>,
}

impl MethodListDelegate {
    /// Create a delegate that writes confirmed choices back to `input`.
    #[must_use]
    pub fn new(input: &Entity<InputState>) -> Self {
        Self {
            input: input.clone(),
            filtered: METHOD_CHOICES.to_vec(),
            selected: None,
        }
    }
}

impl ListDelegate for MethodListDelegate {
    type Item = ListItem;

    fn items_count(&self, _section: usize, _cx: &App) -> usize {
        self.filtered.len()
    }

    fn perform_search(
        &mut self,
        query: &str,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Task<()> {
        self.filtered = METHOD_CHOICES
            .iter()
            .copied()
            .filter(|(label, value)| method_matches(query, label, value))
            .collect();
        self.selected = None;
        Task::ready(())
    }

    fn render_item(
        &mut self,
        ix: IndexPath,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) -> Option<Self::Item> {
        let (label, _) = *self.filtered.get(ix.row)?;
        Some(
            ListItem::new(ix)
                .child(div().text_size(px(typography::BASE)).child(label))
                .selected(self.selected == Some(ix)),
        )
    }

    fn set_selected_index(
        &mut self,
        ix: Option<IndexPath>,
        _window: &mut Window,
        _cx: &mut Context<ListState<Self>>,
    ) {
        self.selected = ix;
    }

    fn confirm(
        &mut self,
        _secondary: bool,
        window: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) {
        let Some(ix) = self.selected else {
            return;
        };
        let Some((_, value)) = self.filtered.get(ix.row).copied() else {
            return;
        };
        let input = self.input.clone();
        input.update(cx, |state, cx| {
            state.replace_all(value, window, cx);
        });
    }
}

/// Create a [`ListState`] for a type-or-pick HTTP method input.
pub fn method_list_state(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ListState<MethodListDelegate>> {
    cx.new(|cx| ListState::new(MethodListDelegate::new(input), window, cx))
}

/// Styled small `Input` wired to a floating suggestion `ListState`.
#[must_use]
pub fn combo_input<D: ListDelegate>(
    input: &Entity<InputState>,
    list: &Entity<ListState<D>>,
    palette: &StreamglassPalette,
) -> Input {
    Input::new(input)
        .small()
        .bordered(true)
        .border_color(palette.control_border.to_hsla())
        .bg(palette.input.to_hsla())
        .list(list)
}

/// Type-or-pick HTTP method field (stores `"*"` or the typed text). The chevron opens every
/// method; typing or ↓ opens matching suggestions, which `Input::list` does not do on click.
#[must_use]
pub fn method_input(
    input: &Entity<InputState>,
    list: &Entity<ListState<MethodListDelegate>>,
    palette: &StreamglassPalette,
) -> Input {
    let target = input.clone();
    combo_input(input, list, palette).suffix(
        Button::new(("method-menu", input.entity_id()))
            .icon(IconName::ChevronDown)
            .xsmall()
            .ghost()
            .cursor_pointer()
            .tooltip("Choose a method")
            .accessibility_label("Choose a method")
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, cx| {
                let current = method_value_from_label(&target.read(cx).value());
                for (label, value) in METHOD_CHOICES.iter().copied() {
                    let target = target.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(current.eq_ignore_ascii_case(value))
                            .on_click(move |_, window, cx| {
                                target.update(cx, |state, cx| {
                                    state.replace_all(value, window, cx);
                                });
                            }),
                    );
                }
                menu
            }),
    )
}

/// Small button styled for action dropdowns; chain `.dropdown_menu(|menu, window, cx| ...)`
/// directly on the returned [`Button`].
#[must_use]
pub fn menu_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    _palette: &StreamglassPalette,
) -> Button {
    // Not `.outline()`: in dark mode that fill is a gray derived from the border color.
    Button::new(id).small().label(label).cursor_pointer()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn method_label_and_value_round_trip() {
        assert_eq!(method_label("*").as_ref(), "* (any)");
        assert_eq!(method_label("").as_ref(), "* (any)");
        assert_eq!(method_label("  *  ").as_ref(), "* (any)");
        assert_eq!(method_label("GET").as_ref(), "GET");
        assert_eq!(method_label("CUSTOM").as_ref(), "CUSTOM");

        assert_eq!(method_value_from_label("* (any)"), "*");
        assert_eq!(method_value_from_label("Any"), "*");
        assert_eq!(method_value_from_label("*"), "*");
        assert_eq!(method_value_from_label("   "), "*");
        assert_eq!(method_value_from_label("POST"), "POST");
        assert_eq!(method_value_from_label(" PROPFIND "), "PROPFIND");
    }

    #[test]
    fn method_matches_filters_case_insensitively() {
        assert!(method_matches("", "* (any)", "*"));
        assert!(method_matches("*", "GET", "GET"));
        assert!(method_matches("any", "* (any)", "*"));
        assert!(method_matches("po", "POST", "POST"));
        assert!(method_matches("post", "GET", "GET"));
        assert!(!method_matches("del", "GET", "GET"));
        assert!(method_matches("del", "DELETE", "DELETE"));
    }
}
