//! Route handling and text diff helpers for utility windows.

use gpui_kit::App;

use crate::bridge::UtilityWindowRoute;
use crate::state::StoreEvent;

/// Message shown when the 8-window cap is reached.
pub const WINDOW_LIMIT_MESSAGE: &str = "Close a window before opening another";

/// Unified patch text for `gpui_kit::component::diff::DiffFile::parse` (Tools ▸ Compare).
/// Uses `similar 3.x` directly, not the 2.x that gpui-component pulls in.
#[must_use]
pub fn unified_patch(
    old_name: &str,
    new_name: &str,
    old: &str,
    new: &str,
    context: usize,
) -> String {
    similar::TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(context)
        .header(old_name, new_name)
        .to_string()
}

/// Whether [`open_route`] owns this route.
#[must_use]
pub fn is_utility_route(route: &UtilityWindowRoute) -> bool {
    matches!(
        route,
        UtilityWindowRoute::Tools { .. }
            | UtilityWindowRoute::Settings { .. }
            | UtilityWindowRoute::ConnectDevice { .. }
            | UtilityWindowRoute::About
    )
}

/// Open or route a utility window. Returns the route unchanged when it is not one of
/// Tools, Settings, Connect a Device or About.
pub fn open_route(route: UtilityWindowRoute, cx: &mut App) -> Option<UtilityWindowRoute> {
    if !is_utility_route(&route) {
        return Some(route);
    }
    crate::window_manager::open_route(route, cx);
    None
}

/// Drain queued routes; anything [`open_route`] does not own goes to `fallback`.
pub fn process_routes(cx: &mut App, fallback: &mut dyn FnMut(UtilityWindowRoute, &mut App)) {
    let store = crate::store(cx);
    let routes = store.update(cx, |s, _| s.take_routes());
    for route in routes {
        if let Some(other) = open_route(route, cx) {
            fallback(other, cx);
        }
    }
}

/// Process routes whenever the store requests one.
pub fn install_route_pump(cx: &mut App, fallback: impl Fn(UtilityWindowRoute, &mut App) + 'static) {
    let store = crate::store(cx);
    cx.subscribe(&store, move |_, event: &StoreEvent, cx| {
        if matches!(event, StoreEvent::RouteRequested(_)) {
            process_routes(cx, &mut |route, cx| fallback(route, cx));
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_patch_has_headers_and_hunks() {
        let patch = unified_patch(
            "a.json",
            "b.json",
            "{\n\"x\": 1\n}\n",
            "{\n\"x\": 2\n}\n",
            3,
        );
        assert!(patch.starts_with("--- a.json\n+++ b.json\n"));
        assert!(patch.contains("-\"x\": 1") && patch.contains("+\"x\": 2"));
    }

    #[test]
    fn utility_routes_are_owned_here() {
        assert!(is_utility_route(&UtilityWindowRoute::About));
        assert!(is_utility_route(&UtilityWindowRoute::Tools {
            tool: None,
            record_id: None
        }));
        assert!(!is_utility_route(&UtilityWindowRoute::Breakpoints {
            record_id: None
        }));
        assert!(!is_utility_route(&UtilityWindowRoute::DetachedInspector {
            record_id: "r".into(),
        }));
    }
}
