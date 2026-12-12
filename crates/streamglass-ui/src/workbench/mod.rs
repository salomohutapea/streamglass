//! Main window workbench (Phase 3.2): toolbar, sidebar (library, paused, favorites,
//! applications, devices, domain tree, footer), quick filters, filter bar, bulk bar, the
//! virtualized traffic table, splitters, the inspector mount slot and the status footer
//! (spec §3.A).
//!
//! Views build on [`crate::state::AppStore`], the tokens in [`crate::theme`] and the
//! actions/contexts in [`crate::actions`]. Traffic rows use `palette.traffic_selection` (§M.10);
//! nav/device/domain rows use `palette.selection`.
//!
//! Engine events are drained into the store by `app::spawn_event_pump` (started by
//! `app::init_streamglass`); the root only re-renders on [`crate::state::StoreEvent`]s and runs
//! the foreground toast ticker so undo-delete windows commit on time.

pub mod common;
pub mod device_control;
pub mod device_switcher;
pub mod filter_bar;
pub mod footer;
pub mod overview;
pub mod panels;
pub mod picture;
pub mod plain_words;
pub mod plan;
pub mod profile_plan;
pub mod root;
pub mod screen_plan;
pub mod sections;
pub mod sidebar;
pub mod toolbar;
pub mod tools_card;
pub mod tools_plan;
pub mod traffic_table;

pub use root::{WorkbenchRoot, inspector_drag_height, inspector_drag_width, sidebar_drag_width};
