//! The provider list row, type badge and add-button labels, shared by the embedded workbench
//! and the core client's settings and authentication screens.
//!
//! Pure drawing: no model, runtime or storage reaches here, only the provider kind of the protocol.
use crate::theme::tokens::palette;

pub const API_KEY_STORED_HINT: &str = "•••• stored";
pub const API_KEY_EMPTY_HINT: &str = "Paste API key";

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
    // `LINK`, not `ACCENT`: Graphite's accent is too dark to be read as text.
    crate::theme::widgets::badge(ui, label, palette().LINK, palette().SURFACE);
}

/// Where a ChatGPT plan's usage and limits are reviewed. The Sign in with ChatGPT guidelines
/// name this page for every "Manage usage" link.
pub const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

/// The label of the link to [`CHATGPT_USAGE_URL`].
pub const MANAGE_USAGE: &str = "Manage usage";

/// The "Manage usage" link of a Codex (Sign in with ChatGPT) provider. It opens the ChatGPT
/// usage page in the browser and says where it goes on hover.
pub fn manage_usage_link(ui: &mut egui::Ui) -> egui::Response {
    let link = ui
        .link(egui::RichText::new(MANAGE_USAGE).size(crate::theme::tokens::FONT_SMALL))
        .on_hover_text(CHATGPT_USAGE_URL);
    if link.clicked() {
        super::web_link::open_web_url(ui.ctx(), egui::OpenUrl::new_tab(CHATGPT_USAGE_URL));
    }
    link
}

#[cfg(test)]
mod tests {
    use super::provider_type_badge;
    use crate::theme::style::{ThemePreset, install_preset, tests::drawn_contrast};

    // Given: every preset
    // When: a provider's type badge is drawn
    // Then: its text reads at 4.5:1 on the badge
    #[test]
    fn the_provider_type_badge_is_readable_in_every_preset() {
        for preset in ThemePreset::ALL {
            let mut harness = egui_kittest::Harness::builder()
                .allow_missing_glyphs()
                .build_ui(move |ui| {
                    install_preset(ui.ctx(), preset);
                    provider_type_badge(ui, "OpenAI-compatible");
                });
            harness.run_steps(3);
            let ratio = drawn_contrast(&harness, "OpenAI-compatible", preset.palette().CANVAS);
            assert!(ratio >= 4.5, "{preset:?}: {ratio}");
        }
    }
}
