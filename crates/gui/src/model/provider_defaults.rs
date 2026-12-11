//! What a new provider starts as. The core owns the values (the template of each kind it
//! offers); this only picks a free name for it.

use workbench_protocol::namespaces::settings::{ProviderKind, ProviderTemplate};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewProvider {
    OpenaiCompatible,
    Openai,
    ClaudeApi,
    Codex,
    ClaudeSubscription,
    Cursor,
    Kimi,
    OpencodeGo,
    Neuralwatt,
    Openrouter,
}

impl NewProvider {
    /// The kind of provider the choice makes.
    pub const fn kind(self) -> ProviderKind {
        match self {
            Self::OpenaiCompatible => ProviderKind::OpenaiCompatible,
            Self::Openai => ProviderKind::Openai,
            Self::ClaudeApi => ProviderKind::Anthropic,
            Self::Codex => ProviderKind::OpenaiCodex,
            Self::ClaudeSubscription => ProviderKind::AnthropicSubscription,
            Self::Cursor => ProviderKind::Cursor,
            Self::Kimi => ProviderKind::KimiSubscription,
            Self::OpencodeGo => ProviderKind::OpencodeGo,
            Self::Neuralwatt => ProviderKind::Neuralwatt,
            Self::Openrouter => ProviderKind::Openrouter,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProviderDefaults {
    pub name: String,
    pub base_url: String,
    pub models: Vec<String>,
    pub default_model: String,
    /// The environment variable the provider reads its key from, when the kind names one.
    pub credential_env: Option<String>,
}

/// The defaults of a new provider of `kind`, from the template the core offers for it (a kind
/// without one starts empty), under the first name `taken` does not refuse.
pub fn new_provider_defaults(
    kind: NewProvider,
    templates: &[ProviderTemplate],
    taken: impl Fn(&str) -> bool,
) -> NewProviderDefaults {
    let template = templates
        .iter()
        .find(|template| template.kind == kind.kind());
    let prefix = template.map_or("provider", |template| template.name_prefix.as_str());
    let mut name = prefix.to_owned();
    let mut suffix = 2;
    while taken(&name) {
        name = format!("{prefix}-{suffix}");
        suffix += 1;
    }
    NewProviderDefaults {
        name,
        base_url: template.map_or_else(String::new, |template| template.base_url.clone()),
        models: template.map_or_else(Vec::new, |template| template.models.clone()),
        default_model: template.map_or_else(String::new, |template| template.default_model.clone()),
        credential_env: template.and_then(|template| template.credential_env.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kimi() -> ProviderTemplate {
        ProviderTemplate {
            kind: ProviderKind::KimiSubscription,
            name_prefix: "kimi".into(),
            base_url: "https://kimi.example.test/v1".into(),
            models: vec!["kimi-a".into()],
            default_model: "kimi-a".into(),
            credential_env: None,
        }
    }

    #[test]
    fn new_provider_names_skip_the_taken_ones_and_values_come_from_the_template() {
        let taken = ["kimi", "kimi-2"];
        let defaults =
            new_provider_defaults(NewProvider::Kimi, &[kimi()], |name| taken.contains(&name));
        assert_eq!(defaults.name, "kimi-3");
        assert_eq!(defaults.base_url, "https://kimi.example.test/v1");
        assert_eq!(defaults.models, ["kimi-a"]);
        assert_eq!(defaults.default_model, "kimi-a");
    }

    #[test]
    fn claude_api_starts_from_its_template_and_skips_a_taken_name() {
        let template = ProviderTemplate {
            kind: ProviderKind::Anthropic,
            name_prefix: "claude-api".into(),
            base_url: "https://api.example.test/v1".into(),
            models: vec!["claude-a".into()],
            default_model: "claude-a".into(),
            credential_env: Some("ANTHROPIC_API_KEY".into()),
        };
        let defaults = new_provider_defaults(NewProvider::ClaudeApi, &[kimi(), template], |name| {
            name == "claude-api"
        });
        assert_eq!(defaults.name, "claude-api-2");
        assert_eq!(defaults.default_model, "claude-a");
        assert_eq!(
            defaults.credential_env.as_deref(),
            Some("ANTHROPIC_API_KEY")
        );
    }

    #[test]
    fn a_kind_without_a_template_starts_empty() {
        let open = new_provider_defaults(NewProvider::OpenaiCompatible, &[kimi()], |_| false);
        assert!(
            open.base_url.is_empty() && open.models.is_empty() && open.default_model.is_empty()
        );
    }
}
