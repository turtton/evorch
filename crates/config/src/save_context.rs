//! Explicit validation scopes for every configuration write.

use std::path::Path;

use crate::save::{
    MaxConcurrentEdit, ProfileKeyEdits, ShowQuotaEdit, StopRuleEdit, SupportsFastEdit,
};
use crate::{Config, ConfigError, LoadOptions};

/// A save must be validated in the layers used by its caller, not guessed from a path.
#[derive(Clone, Copy)]
pub struct LayeredSaveContext<'a> {
    options: &'a LoadOptions,
    edits: ProfileKeyEdits,
}

impl<'a> LayeredSaveContext<'a> {
    pub const fn new(options: &'a LoadOptions) -> Self {
        Self {
            options,
            edits: ProfileKeyEdits::KEEP,
        }
    }

    /// Provider saves of this context also set `show_quota` (`None`: the default) in the same
    /// write. Without it a save keeps the value the profile had.
    #[must_use]
    pub const fn with_show_quota(mut self, show_quota: Option<bool>) -> Self {
        self.edits.show_quota = ShowQuotaEdit::Set(show_quota);
        self
    }

    /// Provider saves of this context also set `max_concurrent_requests` (`None`: unlimited, the
    /// key is removed) in the same write. Without it a save keeps the value the profile had.
    #[must_use]
    pub const fn with_max_concurrent_requests(
        mut self,
        limit: Option<std::num::NonZeroU32>,
    ) -> Self {
        self.edits.max_concurrent_requests = MaxConcurrentEdit::Set(limit);
        self
    }

    const fn key_edits(&self) -> ProfileKeyEdits {
        self.edits
    }

    /// Provider saves of this context also set `stop_at_quota_used_percent` (`None`: removes the
    /// key) in the same write. Without it a save keeps the value the profile had.
    #[must_use]
    pub const fn with_stop_at_quota_used_percent(mut self, percent: Option<u8>) -> Self {
        self.edits.stop_at_quota_used_percent = StopRuleEdit::Set(percent);
        self
    }

    /// Provider saves of this context also set `stop_below_balance_usd` (`None`: removes the key)
    /// in the same write. Without it a save keeps the value the profile had.
    #[must_use]
    pub const fn with_stop_below_balance_usd(mut self, usd: Option<u32>) -> Self {
        self.edits.stop_below_balance_usd = StopRuleEdit::Set(usd);
        self
    }

    /// Provider saves of this context also set `supports_fast` (`false`: removes the key) in the
    /// same write. Without it a save keeps the value the profile had.
    #[must_use]
    pub const fn with_supports_fast(mut self, enabled: bool) -> Self {
        self.edits.supports_fast = SupportsFastEdit::Set(enabled);
        self
    }

    /// Refresh the shared save checks after an approval wait without rebuilding
    /// the approved text. Recompose it at its original position in today's layers.
    ///
    /// # Errors
    /// Returns structure, layer-loading, or model-kind errors before any write.
    pub fn revalidate(
        &self,
        prepared: crate::save::ValidatedSave,
    ) -> Result<crate::save::ValidatedSave, ConfigError> {
        prepared.revalidate(self.scope())
    }

    pub(crate) const fn scope(&self) -> SaveScope<'_> {
        SaveScope::Layered(self.options)
    }
}

/// Contract: this file is the only user layer, plus built-in defaults.
/// No home directory, adjacent included files, environment or CLI values are read.
#[derive(Clone, Copy, Default)]
pub struct StandaloneSaveContext;

impl StandaloneSaveContext {
    const fn scope(&self) -> SaveScope<'_> {
        SaveScope::Standalone
    }

    const fn key_edits(&self) -> ProfileKeyEdits {
        ProfileKeyEdits::KEEP
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SaveScope<'a> {
    Layered(&'a LoadOptions),
    Standalone,
}

impl SaveScope<'_> {
    /// Whether a layer other than the one `text` stands for defines the provider `name`.
    pub(crate) fn defines_provider(
        self,
        path: &Path,
        text: &str,
        name: &str,
    ) -> Result<bool, ConfigError> {
        match self {
            Self::Layered(options) => Config::layers_define_provider(options, path, text, name),
            Self::Standalone => Ok(false),
        }
    }

    /// Whether a layer other than the one `text` stands for defines `key` of the provider `name`.
    pub(crate) fn defines_provider_key(
        self,
        path: &Path,
        text: &str,
        name: &str,
        key: &str,
    ) -> Result<bool, ConfigError> {
        match self {
            Self::Layered(options) => {
                Config::layers_define_provider_key(options, path, text, name, key)
            }
            Self::Standalone => Ok(false),
        }
    }

    pub(crate) fn compose(self, path: &Path, text: &str) -> Result<Config, ConfigError> {
        match self {
            Self::Layered(options) => Config::load_checked_with_file_text(options, path, text),
            Self::Standalone => Config::load_standalone_text(text),
        }
    }
}

macro_rules! save_methods {
    () => {
        /// # Errors
        /// Rejects invalid input, final model kinds, or I/O failures before writing.
        pub fn save_openai_compatible_provider_edit(
            &self,
            path: &Path,
            input: &crate::OpenAiCompatibleProviderInput,
            original_name: Option<&str>,
        ) -> Result<(), ConfigError> {
            crate::save::save_openai_compatible_provider_edit_inner(
                path,
                input,
                original_name,
                self.scope(),
                self.key_edits(),
            )
        }

        /// # Errors
        /// Rejects invalid input, final model kinds, or I/O failures before writing.
        pub fn save_codex_provider_edit(
            &self,
            path: &Path,
            input: &crate::CodexProviderInput,
            original_name: Option<&str>,
            intent: crate::CodexModelIntent,
        ) -> Result<(), ConfigError> {
            crate::save_codex::save_codex_provider_edit_inner(
                path,
                input,
                original_name,
                self.scope(),
                intent,
                self.key_edits(),
            )
        }

        /// # Errors
        /// Rejects invalid input, final model kinds, or I/O failures before writing.
        pub fn save_subscription_provider_edit(
            &self,
            path: &Path,
            input: &crate::SubscriptionProviderInput,
            original_name: Option<&str>,
        ) -> Result<(), ConfigError> {
            crate::save_subscription::save_subscription_provider_edit_inner(
                path,
                input,
                original_name,
                self.scope(),
                self.key_edits(),
            )
        }

        /// # Errors
        /// Rejects invalid final model kinds or I/O failures before writing.
        pub fn delete_provider(&self, path: &Path, name: &str) -> Result<(), ConfigError> {
            crate::save_codex::delete_provider_in_scope(path, name, self.scope())
        }

        /// Sets (`None`: removes) `max_concurrent_requests` of the provider `name` and nothing
        /// else, for a provider of any type. The provider must be defined by `path` itself and
        /// no other layer may define the key; an unchanged value is for the caller to skip.
        ///
        /// # Errors
        /// Rejects a provider this file does not define, a key another layer defines, or I/O
        /// failures before writing.
        pub fn save_provider_request_limit(
            &self,
            path: &Path,
            name: &str,
            limit: Option<std::num::NonZeroU32>,
        ) -> Result<(), ConfigError> {
            crate::save::save_provider_request_limit_in_scope(path, name, limit, self.scope())
        }

        /// Sets `max_resident_sessions`, the one limit on resident Claude Agent SDK sessions for
        /// the whole core, in every profile of `path` that holds it (or, when none does, in the
        /// first Agent SDK profile by name) and changes nothing else of the file. Refused, with
        /// nothing written, when another layer sets the key, when a profile holding it is not an
        /// `agent-sdk` backend or has its type in another layer, or when the file would not be
        /// re-output unchanged.
        ///
        /// # Errors
        /// The refusal, or I/O failures before writing.
        pub fn save_resident_session_limit(
            &self,
            path: &Path,
            limit: std::num::NonZeroU32,
        ) -> Result<(), ConfigError> {
            crate::save_resident::save_resident_session_limit_in_scope(path, limit, self.scope())
        }

        /// Refuses when a layer other than `path` also defines `management_credential` of the
        /// provider `name`: a rename that leaves it behind under the old name would keep that
        /// provider and its key in use. Nothing is written.
        ///
        /// # Errors
        /// The refusal, or I/O failures reading `path`.
        pub fn refuse_management_credential_elsewhere(
            &self,
            path: &Path,
            name: &str,
        ) -> Result<(), ConfigError> {
            crate::save::refuse_management_credential_defined_in_another_layer(
                path,
                name,
                self.scope(),
            )
        }

        /// Sets (`None`: removes) `management_credential` of the provider `name` and nothing
        /// else of it. The provider must be defined by `path` itself.
        ///
        /// # Errors
        /// Rejects an invalid reference, a provider this file does not define, or I/O failures
        /// before writing.
        pub fn save_provider_management_credential(
            &self,
            path: &Path,
            name: &str,
            credential: Option<&crate::ProviderCredentialInput>,
        ) -> Result<(), ConfigError> {
            crate::save::save_provider_management_credential_in_scope(
                path,
                name,
                credential,
                self.scope(),
            )
        }

        /// # Errors
        /// Rejects invalid input, final model kinds, or I/O failures before writing.
        pub fn save_role_profile_bindings(
            &self,
            path: &Path,
            profile: Option<&str>,
            routing: Option<&crate::RoutingConfig>,
            agents: Option<&crate::AgentsConfig>,
        ) -> Result<(), ConfigError> {
            self.save_role_profiles_bindings(
                path,
                &[crate::RoleProfileBindings {
                    profile,
                    routing,
                    agents,
                }],
            )
        }

        /// # Errors
        /// Rejects invalid input, final model kinds, or I/O failures before writing.
        pub fn save_role_profiles_bindings(
            &self,
            path: &Path,
            changes: &[crate::RoleProfileBindings<'_>],
        ) -> Result<(), ConfigError> {
            self.prepare_role_profiles_bindings(path, changes)?.write()
        }

        /// Prepare once, inspect the effective result, then write the same checked bytes.
        /// # Errors
        /// Rejects invalid input and final model kinds before opening any output file.
        pub fn prepare_role_profiles_bindings(
            &self,
            path: &Path,
            changes: &[crate::RoleProfileBindings<'_>],
        ) -> Result<crate::save::ValidatedSave, ConfigError> {
            crate::save::checked_text_for_save(
                path,
                &crate::save_role_profiles::bindings_document(path, changes)?,
                self.scope(),
            )
        }

        /// # Errors
        /// Uses exactly the same validation boundary as a write, without opening a temporary file.
        pub fn preview_role_profiles_bindings(
            &self,
            path: &Path,
            changes: &[crate::RoleProfileBindings<'_>],
        ) -> Result<String, ConfigError> {
            Ok(self
                .prepare_role_profiles_bindings(path, changes)?
                .into_text())
        }

        /// # Errors
        /// Rejects invalid names, final model kinds, or I/O failures before writing.
        pub fn save_role_profile(
            &self,
            path: &Path,
            name: &str,
            profile: &crate::RoleProfileConfig,
        ) -> Result<(), ConfigError> {
            crate::save_role_profiles::save_role_profile_in_scope(path, name, profile, self.scope())
        }

        /// # Errors
        /// Rejects invalid names, final model kinds, or I/O failures before writing.
        pub fn save_project_role_profile(
            &self,
            project_dir: &Path,
            profile: Option<&str>,
        ) -> Result<(), ConfigError> {
            crate::save_role_profiles::save_project_role_profile_in_scope(
                project_dir,
                profile,
                self.scope(),
            )
        }

        /// Checks the project file text that selects `profile` (or clears it) beside `original`,
        /// the text the file held when the caller read it, without reading or writing any file.
        /// The caller writes the returned text only if the file still holds `original`.
        ///
        /// # Errors
        /// Rejects an invalid name, text that is not TOML, or a final configuration that does not
        /// compose.
        pub fn prepare_project_role_profile(
            &self,
            project_dir: &Path,
            original: &str,
            profile: Option<&str>,
        ) -> Result<crate::save::ValidatedSave, ConfigError> {
            let text = crate::save_role_profiles::project_role_profile_text(original, profile)?;
            crate::save::checked_text_beside_previous(
                &crate::project_main_config_path(project_dir),
                original,
                text,
                self.scope(),
            )
        }

        /// # Errors
        /// Rejects invalid names, final model kinds, or I/O failures before writing.
        pub fn delete_role_profile(&self, path: &Path, name: &str) -> Result<(), ConfigError> {
            crate::save_role_profiles::delete_role_profile_in_scope(path, name, self.scope())
        }

        /// # Errors
        /// Rejects invalid final model kinds or I/O failures before writing.
        pub fn save_routing(
            &self,
            path: &Path,
            routing: &crate::RoutingConfig,
        ) -> Result<(), ConfigError> {
            self.save_role_profile_bindings(path, None, Some(routing), None)
        }

        /// # Errors
        /// Rejects invalid final model kinds or I/O failures before writing.
        pub fn save_agent_bindings(
            &self,
            path: &Path,
            agents: &crate::AgentsConfig,
        ) -> Result<(), ConfigError> {
            self.save_role_profile_bindings(path, None, None, Some(agents))
        }

        /// # Errors
        /// Rejects invalid final model kinds or I/O failures before writing.
        pub fn save_routing_and_agents(
            &self,
            path: &Path,
            routing: &crate::RoutingConfig,
            agents: Option<&crate::AgentsConfig>,
        ) -> Result<(), ConfigError> {
            self.save_role_profile_bindings(path, None, Some(routing), agents)
        }

        /// # Errors
        /// Rejects invalid final model kinds or I/O failures before writing.
        pub fn save_sandbox(
            &self,
            path: &Path,
            sandbox: crate::SandboxConfig,
        ) -> Result<(), ConfigError> {
            crate::save_sandbox::save_sandbox_in_scope(path, sandbox, self.scope())
        }

        /// # Errors
        /// Rejects invalid settings, switches another layer would override, or
        /// I/O failures before writing.
        pub fn save_agent_features(
            &self,
            path: &Path,
            features: &crate::AgentFeatures,
        ) -> Result<(), ConfigError> {
            crate::save_agent_features::save_agent_features_in_scope(path, features, self.scope())
        }

        /// # Errors
        /// Rejects invalid input, final model kinds, or I/O failures before writing.
        pub fn save_self_improvement(
            &self,
            path: &Path,
            settings: &crate::SelfImprovementConfig,
        ) -> Result<(), ConfigError> {
            crate::save_self_improvement::save_self_improvement_in_scope(
                path,
                settings,
                self.scope(),
            )
        }
    };
}

impl LayeredSaveContext<'_> {
    save_methods!();

    /// Saves an Anthropic or OpenAI API profile like [`Self::save_openai_compatible_provider_edit`]
    /// (the input's type is `anthropic` or `openai`); `unchanged` names the keys the input holds only as the
    /// effective values it was read from. An edit in place leaves those keys as the file has
    /// them. Any other save of the profile ignores `unchanged`.
    ///
    /// # Errors
    /// Rejects invalid input, final model kinds, or I/O failures before writing.
    pub fn save_anthropic_provider_edit(
        &self,
        path: &Path,
        input: &crate::OpenAiCompatibleProviderInput,
        original_name: Option<&str>,
        unchanged: crate::UnchangedKeys,
    ) -> Result<(), ConfigError> {
        crate::save::save_provider_edit_keeping(
            path,
            input,
            original_name,
            self.scope(),
            self.key_edits(),
            unchanged,
        )
    }
}

impl StandaloneSaveContext {
    save_methods!();
}
