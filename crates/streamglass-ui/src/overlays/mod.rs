//! Overlays and modals (Phase 3.2): command palette (recents in `UiPreferences::palette_recent`),
//! shortcut sheet ([`crate::actions::SHORTCUTS`]), welcome tour, walkthrough, confirm dialog,
//! MCP approval and LAN device prompts, toasts and the update banner (spec §3.J).
//!
//! Set `AppStore::overlay` while an overlay is open so table shortcuts and menus are blocked.
//!
//! [`OverlayHost`] is rendered by the main window as its last child inside a relatively
//! positioned root: it is an absolute layer that only occludes the workbench while a modal is
//! open.

pub mod command_palette;
pub mod confirm_dialog;
pub mod host;
pub mod onboarding;
pub mod security_prompts;
pub mod shortcut_sheet;
pub mod toasts;
pub mod walkthrough;

pub use command_palette::CommandPalette;
pub use confirm_dialog::{ConfirmRequest, confirm};
pub use host::{OVERLAY_TICK, OverlayHost, dismiss, register_overlay_actions, show};
pub use walkthrough::{WalkthroughTargets, register_walkthrough_target};
