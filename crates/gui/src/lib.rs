//! ADR 0007 に基づく egui + egui_dock ベースの workbench GUI。
//!
//! 層構造: `model` (egui 非依存 view model) -> `pty` / `terminal` / `events` (adapter) -> panes/app (Wave 3)。

// The wasm32 build has no connection yet (a browser one follows), so what the shared connection code
// offers is not called there; the desktop build, which does call it, keeps the lint.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

pub mod attachments;
mod composer_input;
pub mod core_client;
#[cfg(not(target_arch = "wasm32"))]
pub mod diff;
mod dock;
mod format;
mod keymap;
#[cfg(not(target_arch = "wasm32"))]
pub mod logging;
mod mcp_settings;
pub mod model;
mod panes;
#[cfg(not(target_arch = "wasm32"))]
mod pty;
mod restore_metrics;
mod rt;
#[cfg(not(target_arch = "wasm32"))]
mod terminal;
/// The check verdict the pull request bar computes, for the test that compares it with the
/// runtime's (`core-client-e2e`).
pub mod pull_request_checks {
    pub use crate::panes::pull_request_widgets::{CheckRow, Verdict, verdict_of_labels};
}
pub mod theme;
pub mod ui_settings;
#[cfg(not(target_arch = "wasm32"))]
pub mod window;
