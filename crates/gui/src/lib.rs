//! ADR 0007 に基づく egui + egui_dock ベースの workbench GUI。
//!
//! 層構造: `model` (egui 非依存 view model) -> `pty` / `terminal` / `events` (adapter) -> panes/app (Wave 3)。

pub mod attachments;
mod composer_input;
pub mod core_client;
pub mod diff;
mod dock;
mod format;
mod keymap;
pub mod logging;
mod mcp_settings;
pub mod model;
mod panes;
mod pty;
mod repaint;
mod restore_metrics;
mod terminal;
/// The check verdict the pull request bar computes, for the test that compares it with the
/// runtime's (`core-client-e2e`).
pub mod pull_request_checks {
    pub use crate::panes::pull_request_widgets::{CheckRow, Verdict, verdict_of_labels};
}
pub mod theme;
pub mod ui_settings;
pub mod window;
