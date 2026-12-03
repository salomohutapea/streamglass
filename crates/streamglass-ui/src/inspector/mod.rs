//! Inspector (Phase 3.2), strictly READ-ONLY (AGENTS.md): header (Right/Below/Window/Export),
//! summary pills, the 5 tabs (Overview, Request, Response, Events, Console), Structured/Raw
//! toggle, timing waterfall, SSE timeline + event list, custom fields card, codecs panel,
//! tunnel and paused-request states (spec §3.B), plus the detached inspector window body (§3.H).
//!
//! Data comes only from `AppStore` (rows, pending gates, settings) and the read methods
//! `UiBackendBridge::get_record_detail` / `get_codecs`. Code panes are `EditorState` rendered
//! with `.readonly(true)`. Breakpoint and script editing open separate windows through
//! [`crate::request_route`]; the only writes reachable from here are the TLS allowlist quick
//! actions (through the engine's `settings_update` validation) and file exports.
//!
//! Exported views: [`InspectorPanel`] (main-window inspector following the table selection)
//! and [`DetachedInspectorWindow`] (per-capture window locked to one record ID).

pub mod code_view;
pub mod console_view;
pub mod custom_fields;
pub mod http_structure;
pub mod http_view;
pub mod json_format;
pub mod overview;
pub mod panel;
pub mod sse_view;
pub mod ui;
pub mod waterfall;

pub use code_view::CodeViewer;
pub use http_structure::{ImagePreview, RequestStructure};
pub use json_format::PreparedJson;
pub use panel::{
    BodyMode, DetachedInspectorWindow, INSPECTOR_CONTEXT, InspectorPanel, record_from_row,
};
pub use waterfall::TimingWaterfall;
