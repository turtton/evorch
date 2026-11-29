//! The provider list row, type badge and add-button labels, shared by the embedded workbench
//! and the core client's settings and authentication screens.
//!
//! Pure drawing: no model, runtime or storage reaches here, only the provider kind of the protocol.
use crate::theme::tokens::palette;

pub const API_KEY_STORED_HINT: &str = "•••• stored — enter to replace";
pub const API_KEY_EMPTY_HINT: &str = "Paste API key (stored in OS keyring)";

pub const fn provider_kind_label(
    kind: workbench_protocol::namespaces::settings::ProviderKind,
) -> &'static str {
    use workbench_protocol::namespaces::settings::ProviderKind as Kind;
    match kind {
        Kind::OpenaiCompatible => "OpenAI-compatible",
        Kind::OpenaiCodex => "Codex subscription",
        Kind::Anthropic => "Claude API",
        Kind::Cursor => "Cursor",
        Kind::AnthropicSubscription => "Claude subscription",
        Kind::Openai => "OpenAI",
        Kind::GithubCopilot => "GitHub Copilot",
        Kind::Openrouter => "OpenRouter",
        Kind::KimiSubscription => "Kimi subscription",
        Kind::OpencodeGo => "OpenCode Go",
        Kind::Neuralwatt => "Neuralwatt",
    }
}

pub fn provider_type_badge(ui: &mut egui::Ui, label: &str) {
    crate::theme::widgets::badge(ui, label, palette().ACCENT, palette().SURFACE);
}
