//! The configuration file behind the `settings` area: how a snapshot is read
//! and how a save is validated and written. Everything here blocks on the file
//! system, so callers run it on the blocking pool, never in a handler.
use config::{
    CodexModelIntent, CodexProviderInput, Config, ConfigError, CredentialRefConfig, LoadOptions,
    ModelEntryConfig, OpenAiCompatibleProviderInput, ProviderBackendConfig,
    ProviderCredentialInput, ProviderProfileConfig, ProviderTypeConfig, SubscriptionBackend,
    SubscriptionProviderInput,
};
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::Arc,
};
use workbench_protocol::namespaces::settings::{
    CredentialRef, MAX_DOCUMENT_BYTES, MAX_INCLUDE_NOTICE_BYTES, MAX_INCLUDE_NOTICES, ModelInput,
    ModelKind, ModelView, OpenaiCompatibleKind, ProviderInput, ProviderKind, ProviderTemplate,
    ProviderView, ResidentSessionsView, RouteEditSkipReason, SettingsProblem, SettingsRevision,
    SettingsSnapshot, SubscriptionKind,
};

/// What a new provider of each kind the screens offer starts as: credential-free, and from the
/// configuration crate's own defaults so a screen keeps no copy of them.
pub(super) fn provider_templates() -> Vec<ProviderTemplate> {
    use config::types::provider as defaults;
    let template =
        |kind, name_prefix: &str, base_url: &str, models: &[&str], default_model: &str| {
            ProviderTemplate {
                kind,
                name_prefix: name_prefix.to_owned(),
                base_url: base_url.to_owned(),
                models: models.iter().map(|id| (*id).to_owned()).collect(),
                default_model: default_model.to_owned(),
                credential_env: None,
            }
        };
    // A hosted gateway names the variable its key is documented under, so a new provider
    // starts reading it rather than another provider's.
    let gateway =
        |kind, name_prefix: &str, base_url: &str, model: &str, env: &str| ProviderTemplate {
            credential_env: Some(env.to_owned()),
            ..template(kind, name_prefix, base_url, &[model], model)
        };
    vec![
        template(ProviderKind::OpenaiCompatible, "openai-compat", "", &[], ""),
        template(
            ProviderKind::OpenaiCodex,
            "codex",
            // No address: Codex always goes to its fixed endpoint.
            "",
            defaults::CODEX_DEFAULT_MODELS,
            defaults::CODEX_DEFAULT_MODEL,
        ),
        template(
            ProviderKind::AnthropicSubscription,
            "claude",
            defaults::CLAUDE_DEFAULT_BASE_URL,
            defaults::CLAUDE_DEFAULT_MODELS,
            defaults::CLAUDE_DEFAULT_MODEL,
        ),
        template(
            ProviderKind::Cursor,
            "cursor",
            defaults::CURSOR_DEFAULT_BASE_URL,
            defaults::CURSOR_DEFAULT_MODELS,
            defaults::CURSOR_DEFAULT_MODEL,
        ),
        template(
            ProviderKind::KimiSubscription,
            "kimi",
            defaults::KIMI_DEFAULT_BASE_URL,
            defaults::KIMI_DEFAULT_MODELS,
            defaults::KIMI_DEFAULT_MODEL,
        ),
        gateway(
            ProviderKind::OpencodeGo,
            "opencode-go",
            defaults::OPENCODE_GO_DEFAULT_BASE_URL,
            defaults::OPENCODE_GO_DEFAULT_MODEL,
            defaults::OPENCODE_GO_API_KEY_ENV,
        ),
        gateway(
            ProviderKind::Neuralwatt,
            "neuralwatt",
            defaults::NEURALWATT_DEFAULT_BASE_URL,
            defaults::NEURALWATT_DEFAULT_MODEL,
            defaults::NEURALWATT_API_KEY_ENV,
        ),
        ProviderTemplate {
            credential_env: match CredentialRefConfig::default() {
                CredentialRefConfig::Env { var } => Some(var),
                CredentialRefConfig::Keyring { .. } => None,
            },
            ..template(
                ProviderKind::Anthropic,
                "claude-api",
                defaults::CLAUDE_DEFAULT_BASE_URL,
                &[defaults::CLAUDE_DEFAULT_MODEL],
                defaults::CLAUDE_DEFAULT_MODEL,
            )
        },
        ProviderTemplate {
            credential_env: Some(defaults::OPENAI_API_KEY_ENV.to_owned()),
            ..template(
                ProviderKind::Openai,
                "openai",
                defaults::OPENAI_DEFAULT_BASE_URL,
                defaults::OPENAI_DEFAULT_MODELS,
                defaults::OPENAI_DEFAULT_MODEL,
            )
        },
        gateway(
            ProviderKind::Openrouter,
            "openrouter",
            defaults::OPENROUTER_DEFAULT_BASE_URL,
            defaults::OPENROUTER_DEFAULT_MODEL,
            defaults::OPENROUTER_API_KEY_ENV,
        ),
    ]
}

mod generated_routes;
mod route_append;
pub(super) use generated_routes::PreparedRoutes;
pub(super) use route_append::RouteAppendPlan;

pub(super) const CONFIG_FILE: &str = "config.toml";

/// Why a save did not write.
#[derive(Debug)]
pub(super) enum SaveError {
    /// The file is not the revision the client quoted.
    Stale,
    /// The text or input is not acceptable. The message is secret-free.
    Invalid(String),
    /// The restart targets would change without a live verified local connection.
    RestartTargets,
    IssueSubmission,
    /// The Discord bindings would change without a verified local human.
    DiscordBinding,
    /// The `github` section would change without a verified local human.
    GithubBinding,
    /// The include list would change without a verified local human.
    IncludeList,
    /// The file could not be read or written.
    Io(String),
    /// The file has no such provider.
    NoSuchProvider,
    /// An included file that decides which routes a role uses changed while routes were being
    /// added. Never leaves the save: the provider is then written without the additions.
    RoutingLayersChanged,
}

impl From<ConfigError> for SaveError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Io(_) => Self::Io("the configuration file could not be accessed".into()),
            other => Self::Invalid(other.to_string()),
        }
    }
}

fn initial_validation_error(error: ConfigError) -> SaveError {
    match error {
        ConfigError::InvalidField { .. } | ConfigError::UnsupportedVersion { .. } => error.into(),
        ConfigError::Io(_) => error.into(),
        _ => SaveError::Invalid(
            "The configuration could not be validated. Check config.toml and the files it includes locally."
                .into(),
        ),
    }
}

fn initial_problem(error: SaveError) -> String {
    super::Failure::from(error).message
}

fn has_initial_additions(
    config: &Config,
    additions: &std::collections::BTreeMap<String, config::RouteCandidateConfig>,
) -> bool {
    additions.iter().all(|(role, candidate)| {
        config.routing.routes.get(role).map(Vec::as_slice) == Some(std::slice::from_ref(candidate))
    })
}

pub(super) struct ConfigStore {
    dir: PathBuf,
    /// The configuration the core started with: the restart-target baseline
    /// when the file on disk does not load.
    startup: Arc<Config>,
    /// Test seam: runs once just before a write replaces the file, to stand in for an external
    /// editor that changes it at that moment.
    #[cfg(test)]
    before_replace: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// What a person should know about the files the configuration includes: files of an old
/// `config.d` that nothing names (so they are not read) and included files that are missing.
/// Names and paths only, bounded in count and length; never a file's content.
fn notices_for_includes(options: &LoadOptions, document: &str) -> Vec<String> {
    let Ok(report) = config::inspect_includes(options, Some(document)) else {
        return Vec::new();
    };
    let mut notices = Vec::new();
    if !report.legacy_unlisted.is_empty() {
        let names: Vec<String> = report
            .legacy_unlisted
            .iter()
            .take(3)
            .map(|path| {
                path.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let more = report.legacy_unlisted.len() - names.len();
        let more = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        notices.push(format!(
            "{} to read the {} file(s) in config.d that are not read ({}{more}).",
            config::legacy_include_step(report.list_defined),
            report.legacy_unlisted.len(),
            names.join(", ")
        ));
    }
    for path in &report.missing {
        notices.push(format!(
            "Included file not found, so it is skipped: {}",
            path.display()
        ));
    }
    notices.truncate(MAX_INCLUDE_NOTICES);
    for notice in &mut notices {
        let mut end = notice.len().min(MAX_INCLUDE_NOTICE_BYTES);
        while !notice.is_char_boundary(end) {
            end -= 1;
        }
        notice.truncate(end);
        *notice = notice.replace(char::is_control, " ");
    }
    notices
}

pub(super) fn revision_of(bytes: &[u8]) -> SettingsRevision {
    SettingsRevision::from_bytes(&Sha256::digest(bytes).into())
}

impl ConfigStore {
    /// The revision of the configuration whose file holds `main`: the digest of its bytes, and
    /// with the included files that define providers also theirs (paths and bytes, in the
    /// order they are layered). A provider form shows the merge of those layers, so an included
    /// file of providers that is added, changed or removed makes a form opened before it stale.
    /// Without such a file the revision is the digest of the file alone, so every other
    /// included file (and the environment, which cannot change in a running core) leaves it as
    /// it was.
    pub(super) fn revision_for(&self, main: &[u8]) -> SettingsRevision {
        let Ok(text) = std::str::from_utf8(main) else {
            return revision_of(main);
        };
        let Ok(report) = config::inspect_includes(&self.options(), Some(text)) else {
            return revision_of(main);
        };
        let layers: Vec<(PathBuf, Vec<u8>)> = report
            .files
            .into_iter()
            .map(|path| {
                let bytes = std::fs::read(&path).unwrap_or_else(|_| b"\0unreadable".to_vec());
                (path, bytes)
            })
            .filter(|(_, bytes)| defines_providers(bytes))
            .collect();
        if layers.is_empty() {
            return revision_of(main);
        }
        let mut digest = Sha256::new();
        digest.update(main);
        for (path, bytes) in layers {
            digest.update(b"\0include\0");
            digest.update(path.as_os_str().as_encoded_bytes());
            digest.update(b"\0");
            digest.update(bytes);
        }
        SettingsRevision::from_bytes(&digest.finalize().into())
    }
}

/// Whether an included file defines a provider; one that cannot be read as TOML counts, so that
/// it is never skipped by mistake.
fn defines_providers(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return true;
    };
    match text.parse::<toml::Table>() {
        Ok(table) => table
            .get("providers")
            .is_some_and(|providers| providers.as_table().is_none_or(|table| !table.is_empty())),
        Err(_) => true,
    }
}

/// What a project may select, as the user configuration defines it: its main file and the files
/// that file includes.
#[derive(Clone, Debug, Default)]
pub(super) struct ProfileNames {
    /// Named role configurations, by name.
    pub(super) names: Vec<String>,
    /// The name the user configuration selects for every project that selects none.
    pub(super) user_selected: Option<String>,
}

/// `text` as the only layer, on top of the built-in one. Two such views differ exactly where the
/// files' own text differs, whatever the files it includes hold; no file is opened.
fn local_view(text: &str) -> Result<Config, ConfigError> {
    Config::load_standalone_text(text)
}

impl ConfigStore {
    pub(super) fn new(dir: PathBuf, startup: Arc<Config>) -> Self {
        Self {
            dir,
            startup,
            #[cfg(test)]
            before_replace: std::sync::Mutex::new(None),
        }
    }

    /// The configuration the core started with.
    pub(super) fn startup(&self) -> &Config {
        &self.startup
    }

    fn path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    /// The core's own configuration directory, which no project may be.
    pub(super) fn dir(&self) -> &Path {
        &self.dir
    }

    fn options(&self) -> LoadOptions {
        LoadOptions {
            user_config_dir: Some(self.dir.clone()),
            read_env: false,
            ..Default::default()
        }
    }

    /// The bytes of the file; an absent file is empty.
    fn read(&self) -> Result<Vec<u8>, SaveError> {
        match std::fs::read(self.path()) {
            Ok(bytes) => Ok(bytes),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(_) => Err(SaveError::Io(
                "the configuration file could not be read".into(),
            )),
        }
    }

    pub(super) fn revision(&self) -> Result<SettingsRevision, SaveError> {
        Ok(self.revision_for(&self.read()?))
    }

    /// The file's text, with the revision of the very bytes it was read from; why it cannot
    /// be shown when it cannot.
    pub(super) fn saved_text(&self) -> (SettingsRevision, Result<String, SettingsProblem>) {
        let bytes = match std::fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(_) => return (revision_of(&[]), Err(SettingsProblem::Unreadable)),
        };
        let revision = self.revision_for(&bytes);
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return (revision, Err(SettingsProblem::DocumentTooLarge));
        }
        let text = String::from_utf8(bytes).map_err(|_| SettingsProblem::Unreadable);
        (revision, text)
    }

    /// What a client reads now. Never fails: a file that does not read or load
    /// is a `problem` of the snapshot.
    /// The snapshot of a file read already by [`Self::saved_text`]: its document, revision and
    /// providers come from those very bytes, so whatever else is made from the same read (the
    /// binding view) quotes the same revision.
    pub(super) fn snapshot_of(
        &self,
        saved: &(SettingsRevision, Result<String, SettingsProblem>),
        applied: Option<&SettingsRevision>,
    ) -> (SettingsSnapshot, crate::setup_diagnostics::Routes) {
        let (revision, text) = saved;
        let mut problem = None;
        let mut document = String::new();
        match text {
            Ok(text) => document.clone_from(text),
            Err(why) => problem = Some(*why),
        }
        let mut providers = Vec::new();
        let mut routes = crate::setup_diagnostics::UNKNOWN_ROUTES;
        let mut include_notices = Vec::new();
        let mut resident_sessions = None;
        if problem.is_none() {
            match Config::load_unresolved_with_file_text(&self.options(), &self.path(), &document) {
                Ok(config) => {
                    routes = super::initial_routing::diagnostic_routes(&config);
                    resident_sessions = resident_sessions_view(&config);
                    providers = config.providers.iter().map(provider_view).collect();
                    include_notices = notices_for_includes(&self.options(), &document);
                }
                Err(_) => problem = Some(SettingsProblem::InvalidConfig),
            }
        }
        let revision = revision.clone();
        (
            SettingsSnapshot {
                revision,
                applied_revision: applied.cloned(),
                apply_failure: None,
                document,
                providers,
                provider_templates: provider_templates(),
                problem,
                include_notices,
                resident_sessions,
            },
            routes,
        )
    }

    /// Replace the whole file with `text`.
    ///
    /// The caller holds the writer lock, so the revision compare, the checks
    /// and the write are one step with respect to every other settings save.
    pub(super) fn save_document(
        &self,
        expected: &SettingsRevision,
        text: &str,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
    ) -> Result<SettingsRevision, SaveError> {
        let current = self.read()?;
        if &self.revision_for(&current) != expected {
            return Err(SaveError::Stale);
        }
        let current_text = String::from_utf8(current)
            .map_err(|_| SaveError::Io("the configuration file is not text".into()))?;
        self.guard_include_list(&current_text, text, verified)?;
        let effective = self.compose(text)?;
        let restart = self.guard_restart_targets(&current_text, text, &effective, verified)?;
        // The core starts with the strict load, which refuses what `compose`
        // only drops (an unknown field): a file that passed only the lenient
        // one would be saved and then not start.
        self.strict_check(text)?;
        self.guard_issue_submission(&current_text, text, &effective, verified)?;
        self.guard_discord(&current_text, text, &effective, verified)?;
        guard_github(&current_text, text, verified)?;
        let discord_before = crate::discord::host::effective_before(&self.dir);
        let discord = Self::discord_proof(&current_text, text, verified);
        self.write(text, expected, restart, discord, verified)?;
        crate::discord::host::owner_saved(&self.dir, discord_before.as_ref(), verified);
        Ok(self.revision_for(text.as_bytes()))
    }

    /// The effective configuration the files hold now (every layer but the project's),
    /// with the revision of the file it was read after.
    pub(super) fn effective(&self) -> Result<(SettingsRevision, Config), SaveError> {
        let revision = self.revision()?;
        Ok((revision, Config::load_unresolved(&self.options())?))
    }

    /// The configuration as the core loads it at start, read again after a write.
    pub(super) fn effective_strict(&self) -> Result<Config, SaveError> {
        Ok(Config::load_strict(&self.options())?)
    }

    /// The named role configurations the user configuration holds (`config.toml` and what it
    /// is composed of), and the one it selects itself. A configuration that does not load
    /// offers none.
    pub(super) fn profile_names(&self) -> ProfileNames {
        Config::load_unresolved(&self.options()).map_or_else(
            |_| ProfileNames::default(),
            |config| ProfileNames {
                names: config.role_profiles.keys().cloned().collect(),
                user_selected: config.role_profile,
            },
        )
    }

    /// The layers a project's runs are composed from: the user configuration and the project's.
    pub(super) fn project_options(&self, root: &Path) -> LoadOptions {
        LoadOptions {
            project_dir: Some(root.to_path_buf()),
            ..self.options()
        }
    }

    pub(super) fn prepare_initial_routing(
        &self,
        command: workbench_protocol::namespaces::settings::PrepareInitialRouting,
        proposal: Option<super::initial_routing::SetupProposal>,
    ) -> Result<super::initial_routing::Prepared, SaveError> {
        use super::initial_routing::{Draft, Prepared};
        use workbench_protocol::namespaces::settings::InitialRoutingPreview;

        let before = self.initial_routing_text(&command.expected_revision)?;
        let path = self.path();
        let options = self.options();
        let current = Config::load_unresolved_with_file_text(&options, &path, &before)
            .map_err(initial_validation_error)?;
        let local = local_view(&before).map_err(initial_validation_error)?;
        let seed = InitialRoutingPreview {
            prepare_id: command.operation_id,
            revision: command.expected_revision,
            destination: path.display().to_string(),
            provider: command.provider,
            default_model: String::new(),
            // Since #1750 no core needs a restart to start the Settings assistant; a core from
            // before it reported `true` here to ask for one.
            started_without_providers: false,
            rows: Vec::new(),
            problems: Vec::new(),
        };
        let Draft {
            mut view,
            additions,
        } = Draft::new(seed, &local, &current, proposal.as_ref());
        if let Err(problem) = self.strict_check_with(&before, initial_validation_error) {
            view.problems.push(initial_problem(problem));
        }
        let change = if view.can_approve() {
            let candidate = config::LayeredSaveContext::new(&options)
                .prepare_route_additions(&path, before, &additions)
                .map_err(initial_validation_error)
                .and_then(|change| {
                    if change.text().len() > MAX_DOCUMENT_BYTES {
                        return Err(SaveError::Invalid(
                            "The added routes would make config.toml too large for Settings."
                                .into(),
                        ));
                    }
                    self.strict_check_with(change.text(), initial_validation_error)?;
                    if !has_initial_additions(change.config(), &additions) {
                        return Err(SaveError::Invalid(
                            "An included file overrides the suggested routes.".into(),
                        ));
                    }
                    Ok(change)
                });
            match candidate {
                Ok(change) => Some(change),
                Err(problem) => {
                    view.problems.push(initial_problem(problem));
                    None
                }
            }
        } else {
            None
        };
        // Never approve a partial display or send a potentially sensitive identifier.
        let encoded = serde_json::to_string(&view).unwrap_or_default();
        if encoded.len() > 16 * 1024
            || view.validate().is_err()
            || secret_guard::SecretRedactor::from_env()
                .redact(&encoded)
                .text
                != encoded
        {
            return Err(SaveError::Invalid(
                "The complete routing preview cannot be displayed safely. Edit the routes locally."
                    .into(),
            ));
        }
        self.check_revision(&view.revision)?;
        Ok(Prepared {
            view,
            change,
            proposal,
        })
    }

    pub(super) fn save_initial_routing(
        &self,
        prepared: super::initial_routing::Prepared,
    ) -> Result<SettingsRevision, SaveError> {
        use super::initial_routing::Draft;

        let view = prepared.view;
        let proposal = prepared.proposal.as_ref();
        let change = prepared
            .change
            .ok_or_else(|| SaveError::Invalid("This routing preview cannot be approved.".into()))?;
        let expected = &view.revision;
        let current = self.initial_routing_text(expected)?;
        let options = self.options();
        let path = self.path();
        let changed = || {
            SaveError::Invalid(
                "The effective routing changed. Prepare and review a new preview.".into(),
            )
        };
        let local = local_view(&current).map_err(|_| changed())?;
        let baseline = Config::load_unresolved_with_file_text(&options, &path, &current)
            .map_err(|_| changed())?;
        let mut seed = view.clone();
        seed.rows.clear();
        seed.problems.clear();
        let latest = Draft::new(seed.clone(), &local, &baseline, proposal);
        if latest.view != view || self.strict_check(&current).is_err() {
            return Err(changed());
        }
        let saved_local = local_view(change.text()).map_err(|_| changed())?;
        let approved_effect =
            Draft::new(seed.clone(), &saved_local, change.config(), proposal).view;
        change.commit_approved(
            &config::LayeredSaveContext::new(&options),
            &current,
            |_| SaveError::Stale,
            |_| changed(),
            |save| {
                let text = save.text();
                if !has_initial_additions(save.config(), &latest.additions)
                    || Draft::new(seed, &saved_local, save.config(), proposal).view
                        != approved_effect
                {
                    return Err(changed());
                }
                // An initial routing only adds approved routes and takes no restart target
                // from the client, so it never carries a local proof: a change is refused.
                self.guard_restart_targets(&current, text, save.config(), None)
                    .map_err(|error| match error {
                        SaveError::RestartTargets => error,
                        _ => changed(),
                    })?;
                self.strict_check(text).map_err(|_| changed())?;
                self.guard_issue_submission(&current, text, save.config(), None)?;
                self.guard_discord(&current, text, save.config(), None)?;
                self.write(text, expected, None, None, None)?;
                Ok(self.revision_for(text.as_bytes()))
            },
        )
    }

    fn initial_routing_text(&self, expected: &SettingsRevision) -> Result<String, SaveError> {
        let before = self.read()?;
        if &self.revision_for(&before) != expected {
            return Err(SaveError::Stale);
        }
        if before.len() > MAX_DOCUMENT_BYTES {
            return Err(SaveError::Invalid(
                "config.toml is too large for an initial routing preview.".into(),
            ));
        }
        String::from_utf8(before)
            .map_err(|_| SaveError::Invalid("config.toml is not valid UTF-8.".into()))
    }

    /// A typed save made by editing the text of the file.
    ///
    /// The caller holds the writer lock. `edit` gets the current text and the effective
    /// configuration and returns the new text; `verify` judges the effective configuration
    /// the new text composes (a key another layer overrides is refused here). The checks
    /// are those of a whole-text save: the revision, the restart targets and the strict
    /// load. Nothing is written when the text does not change.
    pub(super) fn save_edited(
        &self,
        expected: &SettingsRevision,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
        edit: impl FnOnce(&str, &Config) -> Result<String, SaveError>,
        verify: impl FnOnce(&Config) -> Result<(), SaveError>,
    ) -> Result<SettingsRevision, SaveError> {
        self.save_edited_guarded(expected, verified, edit, verify, &|_| Ok(()))
    }

    /// [`Self::save_edited`] with one more check of the text to write, after the revision's and
    /// just before the rename.
    fn save_edited_guarded(
        &self,
        expected: &SettingsRevision,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
        edit: impl FnOnce(&str, &Config) -> Result<String, SaveError>,
        verify: impl FnOnce(&Config) -> Result<(), SaveError>,
        unchanged: &dyn Fn(&str) -> Result<(), SaveError>,
    ) -> Result<SettingsRevision, SaveError> {
        let current = self.read()?;
        if &self.revision_for(&current) != expected {
            return Err(SaveError::Stale);
        }
        let current_text = String::from_utf8(current)
            .map_err(|_| SaveError::Io("the configuration file is not text".into()))?;
        let baseline = Config::load_unresolved(&self.options())?;
        let text = edit(&current_text, &baseline)?;
        self.guard_include_list(&current_text, &text, verified)?;
        let effective = self.compose(&text)?;
        verify(&effective)?;
        let restart = self.guard_restart_targets(&current_text, &text, &effective, verified)?;
        self.strict_check(&text)?;
        if text != current_text {
            self.guard_issue_submission(&current_text, &text, &effective, verified)?;
            self.guard_discord(&current_text, &text, &effective, verified)?;
            guard_github(&current_text, &text, verified)?;
            let discord_before = crate::discord::host::effective_before(&self.dir);
            let discord = Self::discord_proof(&current_text, &text, verified);
            self.write_guarded(
                &text,
                expected,
                restart,
                discord,
                verified,
                Some(&|| unchanged(&text)),
            )?;
            crate::discord::host::owner_saved(&self.dir, discord_before.as_ref(), verified);
        }
        Ok(self.revision_for(text.as_bytes()))
    }

    /// What [`Self::save_provider`] judges before it writes: the revision and the name. Writes
    /// nothing; a save that is refused here is refused there for the same reason.
    pub(super) fn precheck_save(
        &self,
        expected: &SettingsRevision,
        original_name: Option<&str>,
        input: &ProviderInput,
    ) -> Result<(), SaveError> {
        self.check_revision(expected)?;
        let before = Config::load_unresolved(&self.options()).ok();
        let name = input_name(input);
        if original_name != Some(name)
            && before
                .as_ref()
                .is_some_and(|config| config.providers.contains_key(name))
        {
            return Err(SaveError::Invalid(format!(
                "a provider named `{name}` already exists"
            )));
        }
        Ok(())
    }

    /// Write one provider through the configuration crate's typed save, appending the models it
    /// newly enables to the matching routes (`route_append`).
    pub(super) fn save_provider(
        &self,
        expected: &SettingsRevision,
        original_name: Option<&str>,
        input: &ProviderInput,
        catalog: Option<&catalog::ModelCatalog>,
    ) -> Result<Saved, SaveError> {
        self.check_revision(expected)?;
        let before = Config::load_unresolved(&self.options()).ok();
        let name = input_name(input);
        if original_name != Some(name)
            && before
                .as_ref()
                .is_some_and(|config| config.providers.contains_key(name))
        {
            return Err(SaveError::Invalid(format!(
                "a provider named `{name}` already exists"
            )));
        }
        let existing = self.existing_models(original_name.unwrap_or_else(|| input_name(input)))?;
        let effective = before
            .as_ref()
            .and_then(|config| {
                config
                    .providers
                    .get(original_name.unwrap_or_else(|| input_name(input)))
            })
            .map(|profile| profile.models.clone())
            .unwrap_or_default();
        let unchanged = original_name
            .and_then(|original| before.as_ref()?.providers.get(original))
            .map(|profile| unchanged_keys(input, profile))
            .unwrap_or_default();
        // A limit that is what the effective profile already has is not written: a value that a
        // drop-in gives must not be copied into this file, and a key this file has stays as it is.
        let requested = input
            .max_concurrent_requests()
            .and_then(std::num::NonZeroU32::new);
        let current = original_name
            .or(Some(name))
            .and_then(|profile| before.as_ref()?.providers.get(profile))
            .and_then(|profile| profile.max_concurrent_requests);
        // A rename leaves what another layer defines under the old name behind (the limit would
        // vanish from the profile), so it is checked even when the value is the same.
        let renamed = original_name.is_some_and(|original| original != name);
        let limit_edit = (requested != current || renamed).then_some(requested);
        let (requested_percent, requested_usd) = input.stop_rules();
        let kind = input.provider_kind();
        let saved = original_name
            .or(Some(name))
            .and_then(|profile| before.as_ref()?.providers.get(profile));
        let saved_percent = saved.and_then(|p| p.stop_at_quota_used_percent);
        // A Claude plan whose quota is not fetched (the agent-sdk backend, which a new one is
        // until it says otherwise) cannot be judged. What decides it is the kind this save writes
        // and the backend it keeps: only an edit that stays a Claude plan keeps the saved
        // profile's backend, so a plan made from another kind (or a new one) starts on agent-sdk.
        // A rule on quota used is neither set nor changed on it; the one the file has stays.
        let quota_fetched = kind != ProviderKind::AnthropicSubscription
            || saved.is_some_and(|profile| {
                profile.provider_type == ProviderTypeConfig::AnthropicSubscription
                    && profile.quota_supported()
            });
        if !quota_fetched && requested_percent.is_some() && requested_percent != saved_percent {
            return Err(SaveError::Invalid(format!(
                "`{name}` does not fetch its quota (it uses the agent-sdk backend), so a quota used stop rule cannot be set on it"
            )));
        }
        // A stop rule is written only for a kind that judges it, and only when it differs from
        // what the effective profile has (or the profile is renamed, as for the limit above): the
        // keys of a kind that cannot judge them stay as the file has them.
        let percent_edit = (kind.judges_quota_used()
            && quota_fetched
            && (renamed || requested_percent != saved_percent))
            .then_some(requested_percent);
        let usd_edit = (kind.judges_balance()
            && (renamed || requested_usd != saved.and_then(|p| p.stop_below_balance_usd)))
        .then_some(requested_usd);
        // The Management key reference is written for an OpenRouter profile only, and only when it
        // differs from what the effective profile has: a reference the file keeps is carried over
        // by the save itself, as are the other keys a person wrote by hand.
        let management_edit = (kind == ProviderKind::Openrouter)
            .then(|| input.management_credential().map(credential_input))
            .filter(|requested| {
                let current = saved
                    .and_then(|profile| profile.management_credential.as_ref())
                    .map(|reference| credential_input(&credential_ref(reference)));
                *requested != current
            });
        // Fast is turned on for a Custom profile only, and written only when it differs from what
        // the effective profile has (or the profile is renamed, as for the limit above): a value a
        // drop-in gives is never copied into this file, and an unchanged key stays as written.
        let fast_edit = input.supports_fast().filter(|requested| {
            kind == ProviderKind::OpenaiCompatible
                && (renamed || *requested != saved.is_some_and(|profile| profile.supports_fast))
        });
        let provider_edit = |options: &LoadOptions, path: &Path| -> Result<(), ConfigError> {
            let context = config::LayeredSaveContext::new(options);
            // A rename leaves a Management key reference that another layer defines under the old
            // name behind, whether or not this save changes it: refused before anything is edited.
            if renamed
                && kind == ProviderKind::Openrouter
                && let Some(original) = original_name
            {
                context.refuse_management_credential_elsewhere(path, original)?;
            }
            let context = match limit_edit {
                Some(limit) => context.with_max_concurrent_requests(limit),
                None => context,
            };
            let context = match percent_edit {
                Some(percent) => context.with_stop_at_quota_used_percent(percent),
                None => context,
            };
            let context = match usd_edit {
                Some(usd) => context.with_stop_below_balance_usd(usd),
                None => context,
            };
            let context = match fast_edit {
                Some(enabled) => context.with_supports_fast(enabled),
                None => context,
            };
            Self::save_provider_unchecked(
                context,
                path,
                original_name,
                input,
                &existing,
                &effective,
                unchanged,
            )?;
            if let Some(requested) = &management_edit {
                context.save_provider_management_credential(path, name, requested.as_ref())?;
            }
            Ok(())
        };
        let mut routes: Option<RouteAppendPlan> = None;
        let written = self.typed_save_guarded(expected, |options, path| {
            provider_edit(options, path)?;
            let Some(before) = &before else {
                return Ok(None);
            };
            let text = std::fs::read_to_string(path)?;
            let Some(planned) = self.plan_route_append(
                before,
                original_name,
                name,
                catalog,
                &text,
                route_append::Limits::default(),
            ) else {
                return Ok(None);
            };
            routes = Some(planned.plan);
            let Some((text, layers)) = planned.addition else {
                return Ok(None);
            };
            std::fs::write(path, text)?;
            Ok(Some(layers))
        });
        let revision = match written {
            Ok(revision) => revision,
            // The additions never fail the provider save: it is written again without them.
            Err(error) => match &mut routes {
                Some(routes) if routes.has_added() => {
                    routes.skip_added(match error {
                        SaveError::RoutingLayersChanged => RouteEditSkipReason::ConfigChanged,
                        _ => RouteEditSkipReason::UneditableForm,
                    });
                    self.typed_save(expected, provider_edit)?
                }
                _ => return Err(error),
            },
        };
        let after = Config::load_unresolved(&self.options()).ok();
        Ok(Saved {
            revision,
            models_unchanged: before
                .zip(after)
                .is_some_and(|(before, after)| same_but_quota(before, after)),
            route_append: routes,
        })
    }

    /// Set or remove `max_concurrent_requests` of the provider `name` and nothing else, for a
    /// provider of any type. A limit the effective profile already has writes nothing. A key
    /// another layer defines, or a provider only another layer defines, is refused.
    pub(super) fn save_request_limit(
        &self,
        expected: &SettingsRevision,
        name: &str,
        limit: Option<u32>,
    ) -> Result<Saved, SaveError> {
        self.check_revision(expected)?;
        let before = Config::load_unresolved(&self.options())?;
        let limit = limit.and_then(std::num::NonZeroU32::new);
        let current = before
            .providers
            .get(name)
            .ok_or(SaveError::NoSuchProvider)?
            .max_concurrent_requests;
        if current == limit {
            return Ok(Saved {
                revision: expected.clone(),
                models_unchanged: true,
                route_append: None,
            });
        }
        let revision = self.typed_save(expected, |options, path| {
            config::LayeredSaveContext::new(options).save_provider_request_limit(path, name, limit)
        })?;
        Ok(Saved {
            revision,
            models_unchanged: false,
            route_append: None,
        })
    }

    /// Set the core-wide limit on resident Agent SDK sessions and nothing else. A limit the
    /// saved configuration already gives writes nothing and returns `expected`. A value another
    /// layer sets, a profile whose backend is not the Agent SDK, and a file that cannot be
    /// edited without rewriting more than the limit are refused.
    pub(super) fn save_resident_session_limit(
        &self,
        expected: &SettingsRevision,
        limit: u32,
    ) -> Result<SettingsRevision, SaveError> {
        self.check_revision(expected)?;
        let limit = std::num::NonZeroU32::new(limit).ok_or_else(|| {
            SaveError::Invalid("the session limit must be a positive whole number".into())
        })?;
        if Config::load_unresolved(&self.options())?.resident_session_limit()? == limit.get() {
            return Ok(expected.clone());
        }
        self.typed_save(expected, |options, path| {
            config::LayeredSaveContext::new(options).save_resident_session_limit(path, limit)
        })
    }

    /// The provider `name` of the file at `expected`, as the effective configuration holds it.
    pub(super) fn provider_at(
        &self,
        expected: &SettingsRevision,
        name: &str,
    ) -> Result<ProviderProfileConfig, SaveError> {
        self.check_revision(expected)?;
        Config::load_unresolved(&self.options())?
            .providers
            .remove(name)
            .ok_or(SaveError::NoSuchProvider)
    }

    /// Whether a provider of the effective configuration names the keychain `account` as its
    /// credential, whatever its service, in the file at `expected`.
    pub(super) fn account_in_use(
        &self,
        expected: &SettingsRevision,
        account: &str,
    ) -> Result<bool, SaveError> {
        self.check_revision(expected)?;
        Ok(Config::load_unresolved(&self.options())?
            .providers
            .values()
            .any(|profile| {
                [
                    Some(&profile.credential),
                    profile.management_credential.as_ref(),
                ]
                .into_iter()
                .flatten()
                .any(|reference| {
                    matches!(
                        reference,
                        CredentialRefConfig::Keyring { account: used, .. } if used == account
                    )
                })
            }))
    }

    fn save_provider_unchecked(
        context: config::LayeredSaveContext<'_>,
        path: &Path,
        original_name: Option<&str>,
        input: &ProviderInput,
        existing: &[ModelEntryConfig],
        effective: &[ModelEntryConfig],
        unchanged: config::UnchangedKeys,
    ) -> Result<(), ConfigError> {
        let context = match input {
            ProviderInput::OpenaiCompatible { show_quota, .. }
            | ProviderInput::Codex { show_quota, .. }
            | ProviderInput::Subscription { show_quota, .. } => {
                context.with_show_quota(*show_quota)
            }
            ProviderInput::Anthropic { .. } | ProviderInput::Openai { .. } => context,
        };
        let model_entries = |models: &[ModelInput]| model_entries(models, existing, effective);
        match input {
            ProviderInput::Anthropic {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                ..
            } => context.save_anthropic_provider_edit(
                path,
                &OpenAiCompatibleProviderInput {
                    name: name.clone(),
                    provider_type: ProviderTypeConfig::Anthropic,
                    base_url: base_url.clone(),
                    credential: credential_input(credential),
                    models: model_entries(models),
                    excluded_models: excluded_models.clone(),
                    default_model: default_model.clone(),
                },
                original_name,
                unchanged,
            )?,
            ProviderInput::Openai {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                ..
            } => context.save_anthropic_provider_edit(
                path,
                &OpenAiCompatibleProviderInput {
                    name: name.clone(),
                    provider_type: ProviderTypeConfig::OpenAi,
                    base_url: base_url.clone(),
                    credential: credential_input(credential),
                    models: model_entries(models),
                    excluded_models: excluded_models.clone(),
                    default_model: default_model.clone(),
                },
                original_name,
                unchanged,
            )?,
            ProviderInput::OpenaiCompatible {
                name,
                kind,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                ..
            } => context.save_openai_compatible_provider_edit(
                path,
                &OpenAiCompatibleProviderInput {
                    name: name.clone(),
                    provider_type: match kind {
                        OpenaiCompatibleKind::OpenaiCompatible => {
                            ProviderTypeConfig::OpenAiCompatible
                        }
                        OpenaiCompatibleKind::KimiSubscription => {
                            ProviderTypeConfig::KimiSubscription
                        }
                        OpenaiCompatibleKind::OpencodeGo => ProviderTypeConfig::OpenCodeGo,
                        OpenaiCompatibleKind::Neuralwatt => ProviderTypeConfig::Neuralwatt,
                        OpenaiCompatibleKind::Openrouter => ProviderTypeConfig::Openrouter,
                    },
                    base_url: base_url.clone(),
                    credential: credential_input(credential),
                    models: model_entries(models),
                    excluded_models: excluded_models.clone(),
                    default_model: default_model.clone(),
                },
                original_name,
            )?,
            ProviderInput::Codex {
                name,
                account,
                base_url,
                models,
                default_model,
                ..
            } => context.save_codex_provider_edit(
                path,
                &CodexProviderInput {
                    name: name.clone(),
                    account: account.clone(),
                    base_url: base_url.clone(),
                    models: model_entries(models),
                    default_model: default_model.clone(),
                },
                original_name,
                if models.is_empty() {
                    CodexModelIntent::BuiltinDefaults
                } else {
                    CodexModelIntent::ExplicitModels
                },
            )?,
            ProviderInput::Subscription {
                name,
                kind,
                account,
                base_url,
                models,
                excluded_models,
                default_model,
                ..
            } => context.save_subscription_provider_edit(
                path,
                &SubscriptionProviderInput {
                    name: name.clone(),
                    provider_type: match kind {
                        SubscriptionKind::AnthropicSubscription => {
                            ProviderTypeConfig::AnthropicSubscription
                        }
                        SubscriptionKind::Cursor => ProviderTypeConfig::Cursor,
                    },
                    account: account.clone(),
                    base_url: base_url.clone(),
                    models: model_entries(models),
                    excluded_models: excluded_models.clone(),
                    default_model: default_model.clone(),
                },
                original_name,
            )?,
        }
        Ok(())
    }

    /// The models the file itself (not its included files) lists for provider `name`, read as TOML
    /// without validating any other setting. A file whose models cannot be read is not saved
    /// over: that would replace entries whose detail this save cannot see.
    fn existing_models(&self, name: &str) -> Result<Vec<ModelEntryConfig>, SaveError> {
        let text = String::from_utf8(self.read()?)
            .map_err(|_| SaveError::Io("the configuration file is not text".into()))?;
        // The reason is fixed: a parse error would quote the file, which may hold secrets.
        config::provider_models_in_text(&text, name)
            .map(Option::unwrap_or_default)
            .map_err(|_| {
                SaveError::Invalid(format!(
                    "the models of provider `{name}` in the configuration file could not be read, so the provider was not saved over them"
                ))
            })
    }

    pub(super) fn delete_provider(
        &self,
        expected: &SettingsRevision,
        name: &str,
    ) -> Result<SettingsRevision, SaveError> {
        self.check_revision(expected)?;
        self.typed_save(expected, |options, path| {
            config::LayeredSaveContext::new(options).delete_provider(path, name)
        })
    }

    /// A typed save of the configuration crate, held to the strict load the core starts with.
    /// A file that does not pass it already is not edited (the result would not start either).
    ///
    /// The crate edits a copy of the file as it is at `expected`, in a scratch directory, and
    /// the result is checked there; only then does it replace the file, through [`Self::write`]
    /// like every other save. So a result that does not pass is never written (nothing has to
    /// be put back over what another process may have written since), and the revision is
    /// compared again just before the file is replaced. Returns the revision written.
    fn typed_save(
        &self,
        expected: &SettingsRevision,
        save: impl FnOnce(&LoadOptions, &Path) -> Result<(), ConfigError>,
    ) -> Result<SettingsRevision, SaveError> {
        self.typed_save_guarded(expected, |options, path| save(options, path).map(|()| None))
    }

    /// [`Self::typed_save`]; a `save` that returns the digest of the routing layers it judged
    /// is written only while they still have it just before the rename.
    fn typed_save_guarded(
        &self,
        expected: &SettingsRevision,
        save: impl FnOnce(
            &LoadOptions,
            &Path,
        ) -> Result<Option<route_append::RoutingLayers>, ConfigError>,
    ) -> Result<SettingsRevision, SaveError> {
        let original = self.read()?;
        if &self.revision_for(&original) != expected {
            return Err(SaveError::Stale);
        }
        let io = |_| SaveError::Io("the configuration could not be checked".into());
        let original_text = String::from_utf8(original)
            .map_err(|_| SaveError::Io("the configuration file is not text".into()))?;
        self.strict_check(&original_text)?;
        let scratch = Scratch::new()?;
        self.mirror(&scratch, &original_text)?;
        // The copy is only the file the typed save edits. What its include list names is read
        // where it really is, relative to the real directory.
        let options = LoadOptions {
            user_config_dir: Some(scratch.path().to_path_buf()),
            include_base_dir: Some(self.dir.clone()),
            ..self.options()
        };
        let target = scratch.path().join(CONFIG_FILE);
        let layers = save(&options, &target)?;
        let text = String::from_utf8(std::fs::read(&target).map_err(io)?)
            .map_err(|_| SaveError::Io("the configuration file is not text".into()))?;
        self.strict_check(&text)?;
        // A typed save edits what it names and carries no local proof: the configuration
        // crate refuses a change of the restart targets in what it writes.
        let unchanged_layers = || match layers {
            Some(layers) if self.routing_layers(&text) != layers => {
                Err(SaveError::RoutingLayersChanged)
            }
            _ => Ok(()),
        };
        self.write_guarded(&text, expected, None, None, None, Some(&unchanged_layers))?;
        Ok(self.revision_for(text.as_bytes()))
    }

    /// `text` as the file, loaded the way the core loads its configuration: strictly, with
    /// the files its include list names and the project layer the real directory has. The text
    /// takes the place of the file in memory, so nothing is copied or touched.
    fn strict_check(&self, text: &str) -> Result<(), SaveError> {
        self.strict_check_with(text, SaveError::from)
    }

    fn strict_check_with(
        &self,
        text: &str,
        invalid: impl FnOnce(ConfigError) -> SaveError,
    ) -> Result<(), SaveError> {
        Config::load_strict_with_file_text(&self.options(), &self.path(), text).map_err(invalid)?;
        Ok(())
    }

    /// Fills `scratch` with `text` as the file.
    fn mirror(&self, scratch: &Scratch, text: &str) -> Result<(), SaveError> {
        let io = |_| SaveError::Io("the configuration could not be checked".into());
        write_private(&scratch.path().join(CONFIG_FILE), text.as_bytes()).map_err(io)
    }

    pub(super) fn check_revision(&self, expected: &SettingsRevision) -> Result<(), SaveError> {
        if &self.revision()? == expected {
            Ok(())
        } else {
            Err(SaveError::Stale)
        }
    }

    /// `text` composed as the file in the real layers, with the checks every
    /// typed save makes.
    fn compose(&self, text: &str) -> Result<Config, SaveError> {
        Ok(Config::load_checked_with_file_text(
            &self.options(),
            &self.path(),
            text,
        )?)
    }

    /// Only a verified local human may edit issue submission settings, in
    /// either the file's own text or the effective configuration.
    fn guard_issue_submission(
        &self,
        current_text: &str,
        candidate_text: &str,
        effective: &Config,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
    ) -> Result<(), SaveError> {
        if verified.is_some_and(crate::issue_submission::VerifiedLocal::is_live)
            || current_text == candidate_text
        {
            return Ok(());
        }
        let section = |text: &str| {
            let mut parsed: toml::Table =
                toml::from_str(text).map_err(|_| SaveError::IssueSubmission)?;
            Ok::<_, SaveError>(parsed.remove("issue_submission"))
        };
        if section(current_text)? != section(candidate_text)? {
            return Err(SaveError::IssueSubmission);
        }
        let baseline =
            Config::load_unresolved(&self.options()).unwrap_or_else(|_| (*self.startup).clone());
        if baseline.issue_submission != effective.issue_submission {
            return Err(SaveError::IssueSubmission);
        }
        Ok(())
    }

    /// A named role profile that an included file defines (even in part) is that file's: the
    /// screens do not create, change or delete it in the main file, whose copy the included
    /// file would override or extend. `default` is the file's own top level and never named
    /// by an include.
    pub(super) fn refuse_included_profiles(
        &self,
        text: &str,
        profiles: &[String],
    ) -> Result<(), SaveError> {
        for name in profiles
            .iter()
            .filter(|name| name.as_str() != config::DEFAULT_ROLE_PROFILE)
        {
            let defining = config::role_profile_defining_files(&self.options(), text, name)?;
            if let Some(file) = defining.first() {
                return Err(SaveError::Invalid(format!(
                    "Role profile '{name}' is defined in {}; edit that file instead.",
                    file.display()
                )));
            }
        }
        Ok(())
    }

    /// Only a verified local human may change the include list: it names files of this
    /// machine that the core then reads with the authority of the user file. Judged on the
    /// file's own text and before any path the candidate names is opened.
    fn guard_include_list(
        &self,
        current_text: &str,
        candidate_text: &str,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
    ) -> Result<(), SaveError> {
        if verified.is_some_and(crate::issue_submission::VerifiedLocal::is_live)
            || current_text == candidate_text
        {
            return Ok(());
        }
        let list = |text: &str| {
            toml::from_str::<toml::Table>(text).map(|mut table| table.remove("include"))
        };
        // A candidate that is not TOML never reaches the include list; the save fails on it.
        match (list(current_text), list(candidate_text)) {
            (_, Err(_)) => Ok(()),
            (Ok(current), Ok(candidate)) if current == candidate => Ok(()),
            (Err(_), Ok(None)) => Ok(()),
            _ => Err(SaveError::IncludeList),
        }
    }

    /// Only a verified local human may edit the Discord bindings: they name where
    /// messages are read from and replied to, and whether replies need confirmation.
    /// Judged on the file's own text and on the effective configuration, like issue
    /// submission settings.
    fn guard_discord(
        &self,
        current_text: &str,
        candidate_text: &str,
        effective: &Config,
        verified: Option<&crate::issue_submission::VerifiedLocal>,
    ) -> Result<(), SaveError> {
        if verified.is_some_and(crate::issue_submission::VerifiedLocal::is_live)
            || current_text == candidate_text
        {
            return Ok(());
        }
        let section = |text: &str| {
            let mut parsed: toml::Table =
                toml::from_str(text).map_err(|_| SaveError::DiscordBinding)?;
            Ok::<_, SaveError>(parsed.remove("discord"))
        };
        if section(current_text)? != section(candidate_text)? {
            return Err(SaveError::DiscordBinding);
        }
        let baseline =
            Config::load_unresolved(&self.options()).unwrap_or_else(|_| (*self.startup).clone());
        if baseline.discord != effective.discord {
            return Err(SaveError::DiscordBinding);
        }
        Ok(())
    }

    /// The live proof a save that changes the `discord` section relies on; [`Self::write`] checks
    /// it is still live just before the rename, so a connection that went while the save waited
    /// leaves the file as it is. `None` when the section is unchanged.
    fn discord_proof<'a>(
        current_text: &str,
        candidate_text: &str,
        verified: Option<&'a crate::issue_submission::VerifiedLocal>,
    ) -> Option<&'a crate::issue_submission::VerifiedLocal> {
        let section = |text: &str| {
            toml::from_str::<toml::Table>(text)
                .ok()
                .and_then(|mut parsed| parsed.remove("discord"))
        };
        (section(current_text) != section(candidate_text))
            .then_some(verified)
            .flatten()
    }

    /// A restart target is an executable the core may start, so only a verified local
    /// connection (the same OS user, checked by the core on the Unix socket) may change the
    /// targets. Judged on both the file's own text and the effective configuration, so neither
    /// a key moved between layers nor a spelling the parser reads differently gets through.
    /// An omission counts as a removal.
    ///
    /// `Ok(None)` is a save that leaves the targets as they are and needs no proof.
    /// `Ok(Some(proof))` is a change the live `proof` allows; [`Self::write`] checks that it is
    /// still live just before the file is replaced. A change without a live proof is refused.
    ///
    /// When the file as it is now cannot be read as a configuration, the baseline would be the
    /// startup configuration, which is not what the file holds after a local edit. The raw
    /// `core.restart.targets` of the text now and of the candidate are then compared as well,
    /// and a text that is not TOML at all counts as a change.
    fn guard_restart_targets<'a>(
        &self,
        current_text: &str,
        candidate_text: &str,
        candidate_effective: &Config,
        verified: Option<&'a crate::issue_submission::VerifiedLocal>,
    ) -> Result<Option<&'a crate::issue_submission::VerifiedLocal>, SaveError> {
        let candidate_local = local_view(candidate_text)?;
        let current_local = local_view(current_text);
        let current_effective = Config::load_unresolved(&self.options());
        let comparable = current_local.is_ok() && current_effective.is_ok();
        let baseline_local = current_local.unwrap_or_else(|_| (*self.startup).clone());
        let baseline_effective = current_effective.unwrap_or_else(|_| (*self.startup).clone());
        let mut changed = config::reject_restart_target_changes(&baseline_local, &candidate_local)
            .and(config::reject_restart_target_changes(
                &baseline_effective,
                candidate_effective,
            ))
            .is_err();
        if !comparable {
            changed |= match (
                raw_restart_targets(current_text),
                raw_restart_targets(candidate_text),
            ) {
                (Some(current), Some(candidate)) => current != candidate,
                _ => true,
            };
        }
        if !changed {
            return Ok(None);
        }
        verified
            .filter(|proof| proof.is_live())
            .map(Some)
            .ok_or(SaveError::RestartTargets)
    }

    /// Atomic replacement of the file, when it is still the revision `expected`.
    ///
    /// The revision is read again just before the rename and a file that changed since is left
    /// as it is (`Stale`). That narrows the window in which a change by another process can be
    /// overwritten to the gap between this read and the rename; it does not close it, as no
    /// lock is shared with other editors. The temporary file has a name of its own, and one
    /// left behind by a crash does not stop later saves.
    ///
    /// A save that changes the restart targets passes the `restart` proof that allowed it. The
    /// connection may have gone while the save waited for the lock or for the disk, so the
    /// proof is checked again right before the rename, and a lapsed one leaves the file as it is.
    ///
    /// `github` is the proof the caller holds, whatever the save changes: whether the `github`
    /// section changes is judged here, against the bytes the revision was read from, and a
    /// change without a live proof is refused after every other check.
    fn write(
        &self,
        text: &str,
        expected: &SettingsRevision,
        restart: Option<&crate::issue_submission::VerifiedLocal>,
        discord: Option<&crate::issue_submission::VerifiedLocal>,
        github: Option<&crate::issue_submission::VerifiedLocal>,
    ) -> Result<(), SaveError> {
        self.write_guarded(text, expected, restart, discord, github, None)
    }

    /// [`Self::write`] with one more check after the revision's, just before the rename.
    fn write_guarded(
        &self,
        text: &str,
        expected: &SettingsRevision,
        restart: Option<&crate::issue_submission::VerifiedLocal>,
        discord: Option<&crate::issue_submission::VerifiedLocal>,
        github: Option<&crate::issue_submission::VerifiedLocal>,
        precondition: Option<&dyn Fn() -> Result<(), SaveError>>,
    ) -> Result<(), SaveError> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = self.path();
        let io = |_| SaveError::Io("the configuration file could not be written".into());
        let (mut file, temporary) = create_temporary(&path, &NEXT).map_err(io)?;
        let remove = |error: SaveError| {
            let _ = std::fs::remove_file(&temporary);
            error
        };
        // The replacement keeps the mode of the file it replaces: a file made
        // readable by its owner only does not become readable by others.
        if let Ok(existing) = std::fs::metadata(&path)
            && let Err(error) = file.set_permissions(existing.permissions())
        {
            drop(file);
            return Err(remove(io(error)));
        }
        if let Err(error) = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all())
        {
            drop(file);
            return Err(remove(io(error)));
        }
        drop(file);
        #[cfg(test)]
        if let Some(hook) = self
            .before_replace
            .lock()
            .ok()
            .and_then(|mut hook| hook.take())
        {
            hook();
        }
        let current = self.read().map_err(remove)?;
        if &self.revision_for(&current) != expected {
            return Err(remove(SaveError::Stale));
        }
        let github_changed = !github_sections_equal(
            std::str::from_utf8(&current)
                .ok()
                .and_then(raw_github)
                .as_ref(),
            raw_github(text).as_ref(),
        );
        if restart.is_some_and(|proof| !proof.is_live()) {
            return Err(remove(SaveError::RestartTargets));
        }
        if discord.is_some_and(|proof| !proof.is_live()) {
            return Err(remove(SaveError::DiscordBinding));
        }
        if let Some(precondition) = precondition {
            precondition().map_err(remove)?;
        }
        // Last, right before the rename: the precondition reads files and may take a while.
        if github_changed && !github.is_some_and(crate::issue_submission::VerifiedLocal::is_live) {
            return Err(remove(SaveError::GithubBinding));
        }
        std::fs::rename(&temporary, &path).map_err(|error| remove(io(error)))?;
        crate::discord::host::observe_saved(&self.dir);
        crate::github::designation::saved(&self.dir, text);
        crate::github::host::observe_saved(&self.dir);
        // Best effort: the file is replaced already, so a directory that cannot be synced
        // does not fail the save.
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(&self.dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

/// The `core.restart.targets` of a text as it is written, before any typed reading: `None` when
/// the text is not TOML, `Some(None)` when it holds no targets.
fn raw_restart_targets(text: &str) -> Option<Option<toml::Value>> {
    let table: toml::Table = toml::from_str(text).ok()?;
    let mut level = Some(&table);
    let mut found = None;
    for key in ["core", "restart", "targets"] {
        found = level.and_then(|table| table.get(key));
        level = found.and_then(toml::Value::as_table);
    }
    Some(found.cloned())
}

/// The `github` value of a text as it is written: `None` when the text is not TOML,
/// `Some(None)` when it holds none.
fn raw_github(text: &str) -> Option<Option<toml::Value>> {
    let mut table: toml::Table = toml::from_str(text).ok()?;
    Some(table.remove("github"))
}

/// Whether two [`raw_github`] results hold the same section. A text that could not be read
/// counts as a change.
fn github_sections_equal(
    current: Option<&Option<toml::Value>>,
    candidate: Option<&Option<toml::Value>>,
) -> bool {
    match (current, candidate) {
        (Some(None), Some(None)) => true,
        (Some(Some(current)), Some(Some(candidate))) => same_value(current, candidate),
        _ => false,
    }
}

/// `==`, except that floats compare by their bits: an unchanged `nan` is not a change.
fn same_value(left: &toml::Value, right: &toml::Value) -> bool {
    use toml::Value::{Array, Float, Table};
    match (left, right) {
        (Table(left), Table(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, value)| {
                    right.get(key).is_some_and(|other| same_value(value, other))
                })
        }
        (Array(left), Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(a, b)| same_value(a, b))
        }
        (Float(left), Float(right)) => left.to_bits() == right.to_bits(),
        _ => left == right,
    }
}

/// Only a verified local human may change the `github` section. This refuses early;
/// [`ConfigStore::write_guarded`] judges again right before the rename.
fn guard_github(
    current_text: &str,
    candidate_text: &str,
    verified: Option<&crate::issue_submission::VerifiedLocal>,
) -> Result<(), SaveError> {
    if verified.is_some_and(crate::issue_submission::VerifiedLocal::is_live)
        || github_sections_equal(
            raw_github(current_text).as_ref(),
            raw_github(candidate_text).as_ref(),
        )
    {
        return Ok(());
    }
    Err(SaveError::GithubBinding)
}

/// A new temporary file next to `path`, named after this process and the next number of
/// `counter`. A name that is taken (left by a crash, or a reused process id) is skipped.
fn create_temporary(
    path: &Path,
    counter: &std::sync::atomic::AtomicU64,
) -> std::io::Result<(std::fs::File, PathBuf)> {
    let mut attempts = 0;
    loop {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(
            ".{}-{}.tmp",
            std::process::id(),
            counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let temporary = PathBuf::from(name);
        // Never open an existing temporary file (including symlinks).
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => return Ok((file, temporary)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists && attempts < 8 => {
                attempts += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// A new directory only its owner can enter (the copy of a configuration is
/// as private as the configuration itself).
fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// A new file only its owner can read.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

/// A directory for one check, removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, SaveError> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "evorch-settings-check-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        create_private_dir(&path)
            .map_err(|_| SaveError::Io("the configuration could not be checked".into()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The entries a client's model list stands for. A client names a model by id and says
/// whether it is enabled, its kind and its context override; whatever else the file already
/// says about that id (preset, prices, effort levels, edit tool) is kept.
///
/// What the client left as the effective configuration (`effective`: the file with its
/// included files and the provider's defaults) already has it is not written over what the file
/// says: a context window that an included file overrides stays as the file has it, and a model that
/// only the defaults list is not given an explicit kind, so a save that edits nothing of the
/// models writes the same models back.
fn model_entries(
    models: &[ModelInput],
    existing: &[ModelEntryConfig],
    effective: &[ModelEntryConfig],
) -> Vec<ModelEntryConfig> {
    models
        .iter()
        .map(|model| {
            let in_file = existing.iter().find(|entry| entry.id == model.id);
            let was = effective.iter().find(|entry| entry.id == model.id);
            let mut entry = match (in_file, was) {
                (Some(entry), _) => entry.clone(),
                (None, Some(_)) => ModelEntryConfig::enabled(model.id.clone()),
                (None, None) => ModelEntryConfig::enabled_with_inferred_kind(model.id.clone()),
            };
            entry.enabled = model.enabled;
            if let Some(kind) = model.kind {
                let kind = match kind {
                    ModelKind::Chat => config::ModelKind::Chat,
                    ModelKind::ImageGeneration => config::ModelKind::ImageGeneration,
                };
                if was.is_none_or(|was| was.effective_kind() != kind) {
                    entry.kind = Some(kind);
                }
            }
            match was {
                Some(was) if was.context_window == model.context_override => {}
                _ => entry.context_window = model.context_override,
            }
            entry
        })
        .collect()
}

/// The keys of an Anthropic or OpenAI API input that hold what the effective profile already has (the
/// form is opened from it), so that editing something else leaves what the file itself says
/// about them, which a drop-in may be overriding.
fn unchanged_keys(input: &ProviderInput, profile: &ProviderProfileConfig) -> config::UnchangedKeys {
    let (ProviderInput::Anthropic {
        base_url,
        credential,
        models,
        excluded_models,
        default_model,
        ..
    }
    | ProviderInput::Openai {
        base_url,
        credential,
        models,
        excluded_models,
        default_model,
        ..
    }) = input
    else {
        return config::UnchangedKeys::default();
    };
    config::UnchangedKeys {
        base_url: base_url.trim() == profile.base_url,
        credential: *credential == credential_ref(&profile.credential),
        models: models.len() == profile.models.len()
            && models.iter().zip(&profile.models).all(|(sent, was)| {
                let kind = match was.effective_kind() {
                    config::ModelKind::Chat => ModelKind::Chat,
                    config::ModelKind::ImageGeneration => ModelKind::ImageGeneration,
                };
                sent.id == was.id
                    && sent.enabled == was.enabled
                    && sent.kind.is_none_or(|sent| sent == kind)
                    && sent.context_override == was.context_window
            }),
        excluded_models: *excluded_models == profile.excluded_models,
        default_model: *default_model == profile.default_model,
    }
}

/// The reference a save writes for `credential`.
fn credential_input(credential: &CredentialRef) -> ProviderCredentialInput {
    match credential {
        CredentialRef::Env { var } => ProviderCredentialInput::Env { var: var.clone() },
        CredentialRef::Keyring { service, account } => ProviderCredentialInput::Keyring {
            service: service.clone(),
            account: account.clone(),
        },
    }
}

fn input_name(input: &ProviderInput) -> &str {
    match input {
        ProviderInput::OpenaiCompatible { name, .. }
        | ProviderInput::Anthropic { name, .. }
        | ProviderInput::Openai { name, .. }
        | ProviderInput::Codex { name, .. }
        | ProviderInput::Subscription { name, .. } => name,
    }
}

/// The session limit of the saved configuration, or `None` when no saved profile runs on the
/// Agent SDK (or the profiles disagree, which no load accepts).
fn resident_sessions_view(config: &Config) -> Option<ResidentSessionsView> {
    let profiles: Vec<String> = config
        .providers
        .iter()
        .filter(|(_, profile)| profile.new_run_backend() == Some(SubscriptionBackend::AgentSdk))
        .map(|(name, _)| name.clone())
        .collect();
    if profiles.is_empty() {
        return None;
    }
    let set_by = config
        .providers
        .iter()
        .filter(|(_, profile)| {
            matches!(
                profile.backend,
                Some(ProviderBackendConfig::AgentSdk {
                    max_resident_sessions: Some(_),
                    ..
                })
            )
        })
        .map(|(name, _)| name.clone())
        .collect();
    Some(ResidentSessionsView {
        saved: config.resident_session_limit().ok()?,
        running: None,
        set_by,
        profiles,
    })
}

fn provider_view((name, profile): (&String, &ProviderProfileConfig)) -> ProviderView {
    ProviderView {
        name: name.clone(),
        kind: provider_kind(profile.provider_type),
        base_url: profile.base_url.clone(),
        credential: credential_ref(&profile.credential),
        models: profile
            .models
            .iter()
            .map(|model| ModelView {
                id: model.id.clone(),
                enabled: model.enabled,
                kind: match model.effective_kind() {
                    config::ModelKind::Chat => ModelKind::Chat,
                    config::ModelKind::ImageGeneration => ModelKind::ImageGeneration,
                },
                context_override: model.context_window,
            })
            .collect(),
        excluded_models: profile.excluded_models.clone(),
        default_model: profile.default_model.clone(),
        show_quota: profile.show_quota_enabled(),
        quota_supported: profile.quota_supported(),
        max_concurrent_requests: profile
            .max_concurrent_requests
            .map(std::num::NonZeroU32::get),
        stop_at_quota_used_percent: profile.stop_at_quota_used_percent,
        stop_below_balance_usd: profile.stop_below_balance_usd,
        management_credential: profile.management_credential.as_ref().map(credential_ref),
        supports_fast: profile.supports_fast
            && profile.provider_type == ProviderTypeConfig::OpenAiCompatible,
    }
}

/// What a provider save wrote.
pub(super) struct Saved {
    pub revision: SettingsRevision,
    /// The effective configuration is the same but for `show_quota`, so the
    /// models the runs use do not differ from what the file now says.
    pub models_unchanged: bool,
    /// What a provider save did to the routes, when it newly enabled a model.
    pub route_append: Option<RouteAppendPlan>,
}

fn same_but_quota(mut before: Config, mut after: Config) -> bool {
    for profile in before
        .providers
        .values_mut()
        .chain(after.providers.values_mut())
    {
        profile.show_quota = None;
    }
    before == after
}

pub(in crate::areas) fn provider_kind(kind: ProviderTypeConfig) -> ProviderKind {
    match kind {
        ProviderTypeConfig::Anthropic => ProviderKind::Anthropic,
        ProviderTypeConfig::AnthropicSubscription => ProviderKind::AnthropicSubscription,
        ProviderTypeConfig::OpenAi => ProviderKind::Openai,
        ProviderTypeConfig::OpenAiCodex => ProviderKind::OpenaiCodex,
        ProviderTypeConfig::GithubCopilot => ProviderKind::GithubCopilot,
        ProviderTypeConfig::Openrouter => ProviderKind::Openrouter,
        ProviderTypeConfig::OpenAiCompatible => ProviderKind::OpenaiCompatible,
        ProviderTypeConfig::KimiSubscription => ProviderKind::KimiSubscription,
        ProviderTypeConfig::Cursor => ProviderKind::Cursor,
        ProviderTypeConfig::OpenCodeGo => ProviderKind::OpencodeGo,
        ProviderTypeConfig::Neuralwatt => ProviderKind::Neuralwatt,
    }
}

pub(in crate::areas) fn credential_ref(credential: &CredentialRefConfig) -> CredentialRef {
    match credential {
        CredentialRefConfig::Env { var } => CredentialRef::Env { var: var.clone() },
        CredentialRefConfig::Keyring { service, account } => CredentialRef::Keyring {
            service: service.clone(),
            account: account.clone(),
        },
    }
}

#[cfg(test)]
use config::types::provider as corpus_defaults;
#[cfg(test)]
#[path = "../../../../config/shared-test-support/model_id_corpus.rs"]
mod model_id_corpus;

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> ConfigStore {
        ConfigStore::new(dir.to_path_buf(), Arc::new(Config::default()))
    }

    const WITH_TARGET: &str = "version = 2\n[core.restart.targets.web]\npath = \"/usr/bin/true\"\n";

    #[test]
    fn the_wire_inference_of_a_model_kind_is_the_one_of_the_configuration() {
        for id in super::model_id_corpus::model_ids() {
            let wire = match config::ModelKind::infer(id) {
                config::ModelKind::Chat => ModelKind::Chat,
                config::ModelKind::ImageGeneration => ModelKind::ImageGeneration,
            };
            assert_eq!(ModelKind::infer(id), wire, "{id:?}");
        }
        assert_eq!(
            workbench_protocol::namespaces::settings::IMAGE_GENERATION_MODEL_PREFIXES,
            config::types::provider::IMAGE_GENERATION_MODEL_PREFIXES
        );
    }

    // Given: a hosted gateway saved through the typed provider save, under another name
    // When: the effective configuration is read back
    // Then: its type, credential reference, models and quota switch are what was saved
    #[test]
    fn a_hosted_gateway_saved_under_any_name_keeps_its_type_credential_and_quota_switch() {
        for (kind, expected, model) in [
            (
                OpenaiCompatibleKind::OpencodeGo,
                ProviderTypeConfig::OpenCodeGo,
                "kimi-k3",
            ),
            (
                OpenaiCompatibleKind::Neuralwatt,
                ProviderTypeConfig::Neuralwatt,
                "nw-small",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            let input = ProviderInput::OpenaiCompatible {
                name: "my-gateway".into(),
                kind,
                base_url: "https://gateway.example/v1".into(),
                credential: CredentialRef::Env {
                    var: "MY_GATEWAY_KEY".into(),
                },
                models: vec![ModelInput {
                    id: model.into(),
                    enabled: true,
                    kind: None,
                    context_override: None,
                }],
                excluded_models: vec!["hidden".into()],
                default_model: model.into(),
                show_quota: Some(false),
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                supports_fast: false,
            };

            store
                .save_provider(&store.revision().unwrap(), None, &input, None)
                .unwrap();

            let (_, config) = store.effective().unwrap();
            let profile = &config.providers["my-gateway"];
            assert_eq!(profile.provider_type, expected);
            assert_eq!(profile.base_url, "https://gateway.example/v1");
            assert_eq!(
                profile.credential,
                CredentialRefConfig::Env {
                    var: "MY_GATEWAY_KEY".into()
                }
            );
            assert_eq!(profile.default_model, model);
            assert_eq!(profile.excluded_models, ["hidden"]);
            assert!(!profile.show_quota_enabled());
            assert_eq!(
                provider_kind(profile.provider_type),
                match kind {
                    OpenaiCompatibleKind::OpencodeGo => ProviderKind::OpencodeGo,
                    _ => ProviderKind::Neuralwatt,
                }
            );
            // The wire names are part of the contract of every client.
            let wire = serde_json::to_value(provider_kind(profile.provider_type)).unwrap();
            assert_eq!(
                wire,
                if expected == ProviderTypeConfig::OpenCodeGo {
                    "opencode_go"
                } else {
                    "neuralwatt"
                }
            );
        }
    }

    #[test]
    fn the_local_view_never_reads_a_neighbour_of_the_real_directory() {
        let a = local_view("[core]\nidle_grace_secs = 7\n").unwrap();
        assert_eq!(a.core.idle_grace_secs, 7);
        assert!(local_view("this is not toml").is_err());
    }

    #[test]
    fn issue_submission_raw_and_typed_saves_require_live_local_authority() {
        use workbench_authority::{IngressContext, test_support};
        use workbench_protocol::{
            envelope::{Provenance, Surface},
            ids::{ClientId, RunId},
        };

        const BEFORE: &str =
            "include = ['config.d/*.toml']\nversion = 3\n[issue_submission]\nmode = 'confirm'\n";
        const AFTER: &str =
            "include = ['config.d/*.toml']\nversion = 3\n[issue_submission]\nmode = 'auto'\n";
        const REMOVED: &str = "include = ['config.d/*.toml']\nversion = 3\n";
        for typed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            std::fs::write(store.path(), BEFORE).unwrap();
            let dropins = dir.path().join("config.d");
            std::fs::create_dir(&dropins).unwrap();
            // The raw section may not be changed or deleted even when a
            // later user layer hides the change in the effective settings.
            std::fs::write(
                dropins.join("after.toml"),
                BEFORE.replacen("include = ['config.d/*.toml']\n", "", 1),
            )
            .unwrap();

            let person = || Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap());
            let (authority, lease) = test_support::local();
            let save = |next: &str, proof: Option<&crate::issue_submission::VerifiedLocal>| {
                let revision = store.revision().unwrap();
                if typed {
                    store.save_edited(&revision, proof, |_, _| Ok(next.to_owned()), |_| Ok(()))
                } else {
                    store.save_document(&revision, next, proof)
                }
            };
            for forged in [
                IngressContext::unverified(person()),
                IngressContext::system(person()),
                IngressContext::new(
                    Provenance::agent(RunId::new("agent").unwrap()),
                    authority.clone(),
                ),
            ] {
                let proof = crate::issue_submission::verified_local(&forged);
                assert!(matches!(
                    save(AFTER, proof.as_ref()),
                    Err(SaveError::IssueSubmission)
                ));
                assert!(matches!(
                    save(REMOVED, proof.as_ref()),
                    Err(SaveError::IssueSubmission)
                ));
                assert_eq!(store.read().unwrap(), BEFORE.as_bytes());
            }
            let unrelated = format!("{BEFORE}\n[core]\nidle_grace_secs = 5\n");
            assert!(save(&unrelated, None).is_ok());
            let proof =
                crate::issue_submission::verified_local(&IngressContext::new(person(), authority))
                    .unwrap();
            assert!(save(AFTER, Some(&proof)).is_ok());
            lease.revoke();
            assert!(matches!(
                save(REMOVED, Some(&proof)),
                Err(SaveError::IssueSubmission)
            ));
            assert_eq!(store.read().unwrap(), AFTER.as_bytes());
        }
    }

    #[test]
    fn discord_bindings_raw_and_typed_saves_require_live_local_authority() {
        use workbench_authority::{IngressContext, test_support};
        use workbench_protocol::{
            envelope::{Provenance, Surface},
            ids::{ClientId, RunId},
        };

        let binding = |auto_reply: bool| {
            format!(
                "include = ['config.d/*.toml']\nversion = 3\n[discord.bindings.main]\nenabled = true\nproject_root = \"/work/project\"\n\
                 guild_id = \"100\"\nchannel_id = \"200\"\nbot_user_id = \"300\"\n\
                 intake_thread = \"thread-intake\"\ncontent_disclosure_confirmed = true\n\
                 auto_reply = {auto_reply}\n\
                 credential = {{ type = \"keyring\", service = \"evorch\", account = \"discord\" }}\n"
            )
        };
        let (before, after, removed) = (
            binding(false),
            binding(true),
            "include = ['config.d/*.toml']\nversion = 3\n",
        );
        for typed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            std::fs::write(store.path(), &before).unwrap();
            let dropins = dir.path().join("config.d");
            std::fs::create_dir(&dropins).unwrap();
            std::fs::write(
                dropins.join("after.toml"),
                before.replacen("include = ['config.d/*.toml']\n", "", 1),
            )
            .unwrap();

            let person = || Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap());
            let (authority, lease) = test_support::local();
            let save = |next: &str, proof: Option<&crate::issue_submission::VerifiedLocal>| {
                let revision = store.revision().unwrap();
                if typed {
                    store.save_edited(&revision, proof, |_, _| Ok(next.to_owned()), |_| Ok(()))
                } else {
                    store.save_document(&revision, next, proof)
                }
            };
            for forged in [
                IngressContext::unverified(person()),
                IngressContext::system(person()),
                IngressContext::new(
                    Provenance::agent(RunId::new("agent").unwrap()),
                    authority.clone(),
                ),
            ] {
                let proof = crate::issue_submission::verified_local(&forged);
                for next in [after.as_str(), removed] {
                    assert!(matches!(
                        save(next, proof.as_ref()),
                        Err(SaveError::DiscordBinding)
                    ));
                }
                assert_eq!(store.read().unwrap(), before.as_bytes());
            }
            let unrelated = format!("{before}\n[core]\nidle_grace_secs = 5\n");
            assert!(save(&unrelated, None).is_ok());
            let proof =
                crate::issue_submission::verified_local(&IngressContext::new(person(), authority))
                    .unwrap();
            assert!(save(&after, Some(&proof)).is_ok());
            lease.revoke();
            assert!(matches!(
                save(removed, Some(&proof)),
                Err(SaveError::DiscordBinding)
            ));
            assert!(
                String::from_utf8(store.read().unwrap())
                    .unwrap()
                    .contains("auto_reply = true")
            );
        }
    }

    #[test]
    fn a_save_changes_the_revision_and_a_stale_one_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let empty = store.revision().unwrap();
        let first = store
            .save_document(&empty, "version = 2\n[core]\nidle_grace_secs = 5\n", None)
            .unwrap();
        assert_ne!(first, empty);
        assert!(matches!(
            store.save_document(&empty, "version = 2\n", None),
            Err(SaveError::Stale)
        ));
        assert_eq!(store.revision().unwrap(), first);
    }

    #[test]
    fn restart_targets_are_not_changed_by_a_whole_text_save() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), WITH_TARGET).unwrap();
        let store = store(dir.path());
        let revision = store.revision().unwrap();
        for text in [
            "version = 2\n",
            "version = 2\n[core.restart.targets.web]\npath = \"/bin/sh\"\n",
            "version = 2\n[core.restart.targets.other]\npath = \"/usr/bin/true\"\n",
            "version = 2\n[core.restart.targets.web]\npath = \"/usr/bin/true\"\n[core.restart.targets.extra]\npath = \"/bin/ls\"\n",
            "version = 2\ncore = { restart = { targets = {} } }\n",
        ] {
            assert!(
                matches!(
                    store.save_document(&revision, text, None),
                    Err(SaveError::RestartTargets)
                ),
                "{text}"
            );
            assert_eq!(
                std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
                WITH_TARGET
            );
        }
        // Keeping them as they are, in another spelling, is allowed.
        let kept = "version = 2\n[core]\nidle_grace_secs = 9\n[core.restart.targets.web]\npath = \"/usr/bin/true\"\n";
        assert!(store.save_document(&revision, kept, None).is_ok());
    }

    #[test]
    fn restart_resolver_fields_cannot_be_changed_via_settings_save() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(CONFIG_FILE);
        let original = "version = 3\n[core.restart.targets.web]\nargv = ['/bin/nix', 'build']\nresult_suffix = 'bin/core'\nresolve_timeout_secs = 300\n";
        std::fs::write(&file, original).unwrap();
        let store = store(dir.path());
        let revision = store.revision().unwrap();
        for (old, new) in [
            ("'/bin/nix'", "'/bin/other'"),
            ("'build'", "'run'"),
            ("'bin/core'", "'bin/other'"),
            ("300", "301"),
        ] {
            assert!(matches!(
                store.save_document(&revision, &original.replace(old, new), None),
                Err(SaveError::RestartTargets)
            ));
            assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        }
        let kept = format!("{original}\n[core]\nidle_grace_secs = 9\n");
        assert!(store.save_document(&revision, &kept, None).is_ok());
    }

    #[test]
    fn update_target_fields_and_adding_one_need_a_live_verified_local_proof_like_any_target() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(CONFIG_FILE);
        let original = "version = 3\n[core.restart.targets.nix]\nargv = ['/bin/nix', 'build', '{out_link}']\ngui_suffix = 'bin/gui'\ncore_suffix = 'libexec/core'\nresolve_timeout_secs = 300\n";
        std::fs::write(&file, original).unwrap();
        let store = store(dir.path());
        let revision = store.revision().unwrap();
        for (old, new) in [
            ("'{out_link}'", "'--impure'"),
            ("'bin/gui'", "'bin/other'"),
            ("'libexec/core'", "'libexec/other'"),
            ("300", "301"),
        ] {
            assert!(matches!(
                store.save_document(&revision, &original.replace(old, new), None),
                Err(SaveError::RestartTargets)
            ));
        }
        let added = format!(
            "{original}[core.restart.targets.more]\nargv = ['/bin/nix']\ngui_suffix = 'a'\ncore_suffix = 'b'\nresolve_timeout_secs = 1\n"
        );
        assert!(matches!(
            store.save_document(&revision, &added, None),
            Err(SaveError::RestartTargets)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        let (proof, _lease) = local_proof();
        assert!(store.save_document(&revision, &added, Some(&proof)).is_ok());
    }

    const CHANGED_TARGET: &str = "version = 2\n[core.restart.targets.web]\npath = \"/bin/sh\"\n";

    type Proof = crate::issue_submission::VerifiedLocal;

    /// A whole-text or an edited save of `next`, the way each reaches the store.
    fn save_as(
        store: &ConfigStore,
        typed: bool,
        next: &str,
        proof: Option<&Proof>,
    ) -> Result<SettingsRevision, SaveError> {
        let revision = store.revision().unwrap();
        if typed {
            store.save_edited(&revision, proof, |_, _| Ok(next.to_owned()), |_| Ok(()))
        } else {
            store.save_document(&revision, next, proof)
        }
    }

    fn local_proof() -> (Proof, workbench_authority::test_support::Lease) {
        use workbench_authority::{IngressContext, test_support};
        use workbench_protocol::{
            envelope::{Provenance, Surface},
            ids::ClientId,
        };
        let (authority, lease) = test_support::local();
        let person = Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap());
        let proof =
            crate::issue_submission::verified_local(&IngressContext::new(person, authority))
                .unwrap();
        (proof, lease)
    }

    #[test]
    fn restart_targets_change_only_with_a_live_verified_local_proof() {
        use workbench_authority::{IngressContext, TransportAuthority, test_support};
        use workbench_protocol::{
            envelope::{Provenance, Surface},
            ids::{ClientId, RunId},
        };

        for typed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(CONFIG_FILE), WITH_TARGET).unwrap();
            let store = store(dir.path());
            let person = || Provenance::human(Surface::Desktop, ClientId::new("operator").unwrap());
            let (authority, _lease) = test_support::local();
            let (web, _web_lease) = test_support::web(
                "web-principal",
                tokio::time::Instant::now() + std::time::Duration::from_secs(3600),
            );
            let web_person = Provenance::human(Surface::Web, ClientId::new("browser").unwrap());
            for forged in [
                IngressContext::unverified(person()),
                IngressContext::system(person()),
                IngressContext::new(Provenance::agent(RunId::new("agent").unwrap()), authority),
                IngressContext::new(web_person, TransportAuthority::from_web_context(Some(&web))),
            ] {
                let proof = crate::issue_submission::verified_local(&forged);
                assert!(
                    proof.is_none(),
                    "no local proof is issued to a forged context"
                );
                for text in ["version = 2\n", CHANGED_TARGET] {
                    assert!(matches!(
                        save_as(&store, typed, text, proof.as_ref()),
                        Err(SaveError::RestartTargets)
                    ));
                    assert_eq!(store.read().unwrap(), WITH_TARGET.as_bytes());
                }
            }

            let (proof, _lease) = local_proof();
            let renamed = "version = 2\n[core.restart.targets.other]\npath = \"/bin/sh\"\n";
            for text in [CHANGED_TARGET, renamed, "version = 2\n", WITH_TARGET] {
                let revision = save_as(&store, typed, text, Some(&proof)).unwrap();
                assert_eq!(store.read().unwrap(), text.as_bytes());
                assert_eq!(revision, store.revision().unwrap());
            }
        }
    }

    #[test]
    fn a_save_that_keeps_the_restart_targets_needs_no_proof_even_after_a_local_change() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), WITH_TARGET).unwrap();
        let store = store(dir.path());
        let (proof, lease) = local_proof();
        save_as(&store, false, CHANGED_TARGET, Some(&proof)).unwrap();
        lease.revoke();
        let kept = format!("{CHANGED_TARGET}[core]\nidle_grace_secs = 9\n");
        assert!(save_as(&store, false, &kept, None).is_ok());
        assert!(save_as(&store, true, CHANGED_TARGET, None).is_ok());
        assert!(matches!(
            save_as(&store, false, WITH_TARGET, None),
            Err(SaveError::RestartTargets)
        ));
        assert!(matches!(
            save_as(&store, false, WITH_TARGET, Some(&proof)),
            Err(SaveError::RestartTargets)
        ));
        assert_eq!(store.read().unwrap(), CHANGED_TARGET.as_bytes());
    }

    #[test]
    fn a_dropin_cannot_hide_a_restart_target_change_and_a_proof_does_not_excuse_the_rest() {
        const INCLUDE: &str = "include = ['config.d/*.toml']\n";
        let changed = format!("{INCLUDE}{CHANGED_TARGET}");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(CONFIG_FILE),
            format!("{INCLUDE}version = 2\n"),
        )
        .unwrap();
        let dropins = dir.path().join("config.d");
        std::fs::create_dir(&dropins).unwrap();
        std::fs::write(dropins.join("web.toml"), WITH_TARGET).unwrap();
        let store = store(dir.path());
        // The included file wins, so the effective targets do not change: the file's own do.
        assert!(matches!(
            save_as(&store, false, &changed, None),
            Err(SaveError::RestartTargets)
        ));
        let (proof, _lease) = local_proof();
        for invalid in [
            &format!("{INCLUDE}version = 2\n[core.restart.targets.web]\npath = \"relative\"\n"),
            &format!(
                "{INCLUDE}version = 2\n[core.restart.targets.web]\npath = \"/bin/sh\"\nunknown = 1\n"
            ),
        ] {
            assert!(
                save_as(&store, false, invalid, Some(&proof)).is_err(),
                "{invalid}"
            );
        }
        let stale = SettingsRevision::from_bytes(&[7; 32]);
        assert!(matches!(
            store.save_document(&stale, &changed, Some(&proof)),
            Err(SaveError::Stale)
        ));
        assert_eq!(
            store.read().unwrap(),
            format!("{INCLUDE}version = 2\n").as_bytes()
        );
        assert!(save_as(&store, false, &changed, Some(&proof)).is_ok());
    }

    #[test]
    fn a_proof_that_lapses_before_the_rename_leaves_the_file_as_it_was() {
        for typed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(CONFIG_FILE), WITH_TARGET).unwrap();
            let store = store(dir.path());
            let (proof, lease) = local_proof();
            *store.before_replace.lock().unwrap() = Some(Box::new(move || lease.revoke()));
            assert!(matches!(
                save_as(&store, typed, CHANGED_TARGET, Some(&proof)),
                Err(SaveError::RestartTargets)
            ));
            assert_eq!(store.read().unwrap(), WITH_TARGET.as_bytes());
            assert_eq!(files_of(dir.path()), [CONFIG_FILE]);
        }
    }

    // Given: a save that adds a Discord binding with a live proof
    // When: the connection goes after the replacement was written beside the file, just before the
    //       rename (whole-text and typed saves; a save that leaves `discord` alone is not asked)
    // Then: the file stays as it was, the error is the Discord one (not the restart-target one),
    //       and no temporary file is left
    #[test]
    fn a_discord_proof_that_lapses_before_the_rename_leaves_the_file_as_it_was() {
        const BEFORE: &str = "version = 3\n";
        const WITH_BINDING: &str = "version = 3\n[discord.bindings.mine]\nproject_root = \"/work/project\"\nguild_id = \"100\"\nchannel_id = \"200\"\nbot_user_id = \"300\"\nintake_thread = \"thread-1\"\ncredential = { type = \"keyring\", service = \"evorch\", account = \"discord\" }\n";
        for typed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(CONFIG_FILE), BEFORE).unwrap();
            let store = store(dir.path());
            let (proof, lease) = local_proof();
            *store.before_replace.lock().unwrap() = Some(Box::new(move || lease.revoke()));
            assert!(matches!(
                save_as(&store, typed, WITH_BINDING, Some(&proof)),
                Err(SaveError::DiscordBinding)
            ));
            assert_eq!(store.read().unwrap(), BEFORE.as_bytes());
            assert_eq!(files_of(dir.path()), [CONFIG_FILE]);

            let (proof, lease) = local_proof();
            *store.before_replace.lock().unwrap() = Some(Box::new(move || lease.revoke()));
            let unrelated = "version = 3\n# a comment\n";
            assert!(save_as(&store, typed, unrelated, Some(&proof)).is_ok());
        }
    }

    const GITHUB: &str = "version = 3\n[github]\ncomments_per_hour = 2\n[github.bindings.app]\nproject_root = \"/work/app\"\nintake_thread = \"intake-app\"\nrepos = [\"octo/app\"]\n";

    fn github_store(text: &str) -> (tempfile::TempDir, ConfigStore) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), text).unwrap();
        let store = store(dir.path());
        (dir, store)
    }

    fn assert_untouched(dir: &tempfile::TempDir, store: &ConfigStore, text: &str) {
        assert_eq!(store.read().unwrap(), text.as_bytes());
        assert_eq!(files_of(dir.path()), [CONFIG_FILE]);
    }

    // Given: a file with a `[github]` section
    // When: every writer is asked to change or remove it without a live verified-local proof
    // Then: each refuses with the GitHub error and leaves the file; a live proof is accepted
    #[test]
    fn github_change_without_live_proof_refused_at_every_write_path() {
        let changed = GITHUB.replace("comments_per_hour = 2", "comments_per_hour = 3");
        for next in [changed.as_str(), "version = 3\n"] {
            let (dir, store) = github_store(GITHUB);
            let (dead, lease) = local_proof();
            lease.revoke();
            let revision = store.revision().unwrap();
            for proof in [None, Some(&dead)] {
                for typed in [false, true] {
                    assert!(matches!(
                        save_as(&store, typed, next, proof),
                        Err(SaveError::GithubBinding)
                    ));
                }
            }
            // The write of an initial routing, which carries no proof.
            assert!(matches!(
                store.write(next, &revision, None, None, None),
                Err(SaveError::GithubBinding)
            ));
            // The typed save that the route edit uses.
            assert!(matches!(
                store.typed_save(&revision, |_, path| {
                    std::fs::write(path, next).unwrap();
                    Ok(())
                }),
                Err(SaveError::GithubBinding)
            ));
            assert_untouched(&dir, &store, GITHUB);
            let (proof, _lease) = local_proof();
            assert!(save_as(&store, false, next, Some(&proof)).is_ok());
            assert_eq!(store.read().unwrap(), next.as_bytes());
        }
    }

    // Given: the edit a Discord editor save makes, which also changes `[github]`
    // When: the connection is not verified, or goes while the save reads included files
    // Then: neither change is written
    #[test]
    fn a_discord_edit_that_also_changes_github_is_refused() {
        const BINDING: &str = "[discord.bindings.mine]\nproject_root = \"/work/project\"\nbot_user_id = \"300\"\nintake_thread = \"thread-1\"\ncredential = { type = \"keyring\", service = \"evorch\", account = \"discord\" }\n[discord.bindings.mine.guilds.100.channels.200]\n";
        let next = format!(
            "{}{BINDING}",
            GITHUB.replace("comments_per_hour = 2", "comments_per_hour = 3")
        );
        let (dir, store) = github_store(GITHUB);
        assert!(save_as(&store, true, &next, None).is_err());
        assert_untouched(&dir, &store, GITHUB);

        let (proof, lease) = local_proof();
        let revision = store.revision().unwrap();
        assert!(matches!(
            store.save_edited_guarded(
                &revision,
                Some(&proof),
                |_, _| Ok(next.clone()),
                |_| Ok(()),
                &|_| {
                    lease.revoke();
                    Ok(())
                },
            ),
            Err(SaveError::GithubBinding)
        ));
        assert_untouched(&dir, &store, GITHUB);
    }

    #[test]
    fn github_proof_lapsing_inside_precondition_leaves_file_and_removes_temporary() {
        let (dir, store) = github_store(GITHUB);
        let changed = GITHUB.replace("octo/app", "octo/other");
        let (proof, lease) = local_proof();
        let revision = store.revision().unwrap();
        let result = store.write_guarded(
            &changed,
            &revision,
            None,
            None,
            Some(&proof),
            Some(&|| {
                lease.revoke();
                Ok(())
            }),
        );
        assert!(matches!(result, Err(SaveError::GithubBinding)));
        assert_untouched(&dir, &store, GITHUB);
    }

    #[test]
    fn unchanged_github_ignores_a_proof_lapsing_inside_precondition() {
        let (dir, store) = github_store(GITHUB);
        let unrelated = format!("{GITHUB}[core]\nidle_grace_secs = 5\n");
        let (proof, lease) = local_proof();
        let revision = store.revision().unwrap();
        store
            .write_guarded(
                &unrelated,
                &revision,
                None,
                None,
                Some(&proof),
                Some(&|| {
                    lease.revoke();
                    Ok(())
                }),
            )
            .unwrap();
        assert_untouched(&dir, &store, &unrelated);
    }

    #[test]
    fn github_proof_lapsing_before_rename_leaves_file() {
        let changed = GITHUB.replace("octo/app", "octo/other");
        for typed in [false, true] {
            let (dir, store) = github_store(GITHUB);
            let (proof, lease) = local_proof();
            *store.before_replace.lock().unwrap() = Some(Box::new(move || lease.revoke()));
            assert!(matches!(
                save_as(&store, typed, &changed, Some(&proof)),
                Err(SaveError::GithubBinding)
            ));
            assert_untouched(&dir, &store, GITHUB);
        }
    }

    #[test]
    fn first_save_creating_github_needs_proof() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        for typed in [false, true] {
            assert!(matches!(
                save_as(&store, typed, GITHUB, None),
                Err(SaveError::GithubBinding)
            ));
        }
        assert!(files_of(dir.path()).is_empty());
        let (proof, _lease) = local_proof();
        save_as(&store, false, GITHUB, Some(&proof)).unwrap();
        assert_untouched(&dir, &store, GITHUB);
    }

    #[test]
    fn unrelated_save_with_unchanged_github_needs_no_proof() {
        for typed in [false, true] {
            let (dir, store) = github_store(GITHUB);
            let unrelated = format!("# a comment\n{GITHUB}[core]\nidle_grace_secs = 5\n");
            save_as(&store, typed, &unrelated, None).unwrap();
            assert_untouched(&dir, &store, &unrelated);
        }
    }

    #[test]
    fn include_with_github_needs_no_github_proof_and_changes_nothing() {
        const MAIN: &str = "include = ['extra.toml']\nversion = 3\n";
        let (dir, store) = github_store(MAIN);
        let included = dir.path().join("extra.toml");
        std::fs::write(&included, GITHUB).unwrap();
        let unrelated = format!("{MAIN}[core]\nidle_grace_secs = 5\n");
        for typed in [false, true] {
            save_as(&store, typed, &unrelated, None).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&included).unwrap(), GITHUB);
        assert_eq!(
            config::read_github(dir.path()),
            config::GithubRead::Observed(config::GithubSettings::default())
        );
    }

    const GITHUB_NAN: &str = "version = 3\n[github]\ncomments_per_hour = nan\n[github.bindings.app]\nproject_root = \"/work/app\"\nrepos = [\"octo/app\"]\npoll_interval_minutes = 5\nweights = [nan, -nan, 1.5]\n";

    #[test]
    fn unchanged_github_holding_nan_needs_no_proof() {
        for typed in [false, true] {
            let (dir, store) = github_store(GITHUB_NAN);
            let unrelated = format!("{GITHUB_NAN}[core]\nidle_grace_secs = 5\n");
            save_as(&store, typed, &unrelated, None).unwrap();
            assert_untouched(&dir, &store, &unrelated);
        }
    }

    #[test]
    fn github_change_beside_nan_needs_proof() {
        let changed = GITHUB_NAN.replace("poll_interval_minutes = 5", "poll_interval_minutes = 6");
        for typed in [false, true] {
            let (dir, store) = github_store(GITHUB_NAN);
            assert!(matches!(
                save_as(&store, typed, &changed, None),
                Err(SaveError::GithubBinding)
            ));
            assert_untouched(&dir, &store, GITHUB_NAN);
        }
    }

    #[test]
    fn a_file_that_does_not_load_has_its_own_targets_as_the_baseline() {
        // The core started without targets; the file now has some, and does not load.
        const UNLOADABLE: &str = "version = 2\n[core]\nidle_grace_secs = \"x\"\n[core.restart.targets.web]\npath = \"/usr/bin/true\"\n";
        const NO_TARGETS_UNLOADABLE: &str = "version = 2\n[core]\nidle_grace_secs = \"x\"\n";
        const REPAIRED: &str = "version = 2\n";
        let cases = [
            // The candidate equals the startup targets but not the ones the file holds now.
            (UNLOADABLE, REPAIRED, false),
            // Not TOML at all.
            ("this is not toml", REPAIRED, false),
            // The file's raw targets and the candidate's match, and so do the startup's.
            (NO_TARGETS_UNLOADABLE, REPAIRED, true),
        ];
        for (current, candidate, unverified_saves) in cases {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join(CONFIG_FILE), current).unwrap();
            let store = store(dir.path());
            let result = save_as(&store, false, candidate, None);
            if unverified_saves {
                result.unwrap();
                assert_eq!(store.read().unwrap(), candidate.as_bytes());
            } else {
                assert!(
                    matches!(result, Err(SaveError::RestartTargets)),
                    "{current}"
                );
                assert_eq!(store.read().unwrap(), current.as_bytes());
                let (proof, _lease) = local_proof();
                save_as(&store, false, candidate, Some(&proof)).unwrap();
                assert_eq!(store.read().unwrap(), candidate.as_bytes());
            }
        }
    }

    #[test]
    fn a_text_that_does_not_load_is_refused_and_the_file_stays() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let revision = store.revision().unwrap();
        assert!(matches!(
            store.save_document(&revision, "version = 2\n[core\n", None),
            Err(SaveError::Invalid(_))
        ));
        assert!(!dir.path().join(CONFIG_FILE).exists());
    }

    #[cfg(unix)]
    /// The copy a strict check makes is as private as the configuration: only
    /// its owner can enter the directory or read the files, whatever the umask.
    #[test]
    fn the_scratch_copy_of_a_configuration_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let scratch = Scratch::new().unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(scratch.path()), 0o700);
        let file = scratch.path().join(CONFIG_FILE);
        write_private(&file, b"version = 3\n").unwrap();
        assert_eq!(mode(&file), 0o600);
        let nested = scratch.path().join("config.d");
        create_private_dir(&nested).unwrap();
        assert_eq!(mode(&nested), 0o700);
    }

    fn provider_input(name: &str) -> ProviderInput {
        ProviderInput::OpenaiCompatible {
            name: name.into(),
            kind: OpenaiCompatibleKind::OpenaiCompatible,
            base_url: "https://llm.example.invalid/v1".into(),
            credential: CredentialRef::Env {
                var: "EVORCH_TEST_ABSENT_KEY".into(),
            },
            models: vec![ModelInput {
                id: "m".into(),
                enabled: true,
                kind: None,
                context_override: None,
            }],
            excluded_models: vec![],
            default_model: "m".into(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        }
    }

    /// Makes the next write see `text` in the file at the moment it would replace it, as an
    /// external editor saving in between would.
    fn external_edit_before_replace(store: &ConfigStore, dir: &Path, text: &'static str) {
        let file = dir.join(CONFIG_FILE);
        *store.before_replace.lock().unwrap() = Some(Box::new(move || {
            std::fs::write(file, text).unwrap();
        }));
    }

    fn files_of(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    const EXTERNAL: &str = "version = 2\n[core]\nidle_grace_secs = 99\n";

    // Given: a whole-text save that passed every check against the revision it quoted
    // When: another process rewrites the file just before the save replaces it
    // Then: the save is stale, the other process's text stays and no temporary file is left
    #[test]
    fn a_whole_text_save_does_not_replace_a_file_changed_just_before_the_rename() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let empty = store.revision().unwrap();
        external_edit_before_replace(&store, dir.path(), EXTERNAL);
        assert!(matches!(
            store.save_document(&empty, "version = 2\n[core]\nidle_grace_secs = 5\n", None),
            Err(SaveError::Stale)
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            EXTERNAL
        );
        assert_eq!(files_of(dir.path()), [CONFIG_FILE]);
    }

    // Given: a text-edit save (the one the role bindings and feature options use)
    // When: another process rewrites the file just before the replacement
    // Then: it is stale and the other process's text stays
    #[test]
    fn an_edited_save_does_not_replace_a_file_changed_just_before_the_rename() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), "version = 2\n").unwrap();
        let store = store(dir.path());
        let revision = store.revision().unwrap();
        external_edit_before_replace(&store, dir.path(), EXTERNAL);
        let saved = store.save_edited(
            &revision,
            None,
            |_, _| Ok("version = 2\n[core]\nidle_grace_secs = 5\n".into()),
            |_| Ok(()),
        );
        assert!(matches!(saved, Err(SaveError::Stale)));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            EXTERNAL
        );
        assert_eq!(files_of(dir.path()), [CONFIG_FILE]);
    }

    // Given: a typed provider save and a typed provider delete that quoted the current revision
    // When: another process rewrites the file while they run, just before the replacement
    // Then: both are stale and write nothing over the other process's text
    #[test]
    fn typed_saves_do_not_replace_a_file_changed_just_before_the_rename() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let empty = store.revision().unwrap();
        external_edit_before_replace(&store, dir.path(), EXTERNAL);
        assert!(matches!(
            store.save_provider(&empty, None, &provider_input("local"), None),
            Err(SaveError::Stale)
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            EXTERNAL
        );

        let saved = store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        let after_save = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert_eq!(saved.revision, revision_of(after_save.as_bytes()));
        external_edit_before_replace(&store, dir.path(), EXTERNAL);
        assert!(matches!(
            store.delete_provider(&saved.revision, "local"),
            Err(SaveError::Stale)
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            EXTERNAL
        );
        assert_eq!(files_of(dir.path()), [CONFIG_FILE]);
    }

    // Given: a typed save and a delete
    // When: nothing else touches the file
    // Then: the file holds what was saved, they return the revision of it and leave no
    //       temporary file
    #[test]
    fn typed_saves_write_the_file_and_report_its_revision() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let saved = store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        let text = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(text.contains("local"), "{text}");
        assert_eq!(saved.revision, store.revision().unwrap());
        let deleted = store.delete_provider(&saved.revision, "local").unwrap();
        let text = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        assert!(!text.contains("local"), "{text}");
        assert_eq!(deleted, store.revision().unwrap());
        assert_eq!(files_of(dir.path()), [CONFIG_FILE]);
    }

    // Given: provider `local` whose idle-compaction override lives in an included file
    // When: it is renamed or deleted through the typed saves
    // Then: both are refused naming the key, and the file is not changed by a byte
    #[test]
    fn a_provider_removal_that_strands_a_dropin_idle_override_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        std::fs::write(store.path(), "include = ['config.d/*.toml']\nversion = 3\n").unwrap();
        let saved = store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        std::fs::create_dir_all(dir.path().join("config.d")).unwrap();
        std::fs::write(
            dir.path().join("config.d/idle.toml"),
            "[compaction.idle.providers.local]\ndelay = 7\n",
        )
        .unwrap();
        let before = std::fs::read(dir.path().join(CONFIG_FILE)).unwrap();

        let renamed = store
            .save_provider(
                &saved.revision,
                Some("local"),
                &provider_input("moved"),
                None,
            )
            .map(|_| ());
        let deleted = store.delete_provider(&saved.revision, "local").map(|_| ());

        for result in [renamed, deleted] {
            match result {
                Err(SaveError::Invalid(message)) => {
                    assert!(
                        message.contains("compaction.idle.providers.local"),
                        "{message}"
                    );
                }
                other => panic!("expected a refusal, got {other:?}"),
            }
        }
        assert_eq!(std::fs::read(dir.path().join(CONFIG_FILE)).unwrap(), before);
    }

    #[test]
    fn provider_save_rejects_name_collisions_without_replacing_existing_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let local = store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        let saved = store
            .save_provider(&local.revision, None, &provider_input("old"), None)
            .unwrap();
        let before = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();

        for original_name in [None, Some("old")] {
            assert!(matches!(
                store.save_provider(&saved.revision, original_name, &provider_input("local"), None),
                Err(SaveError::Invalid(message)) if message.contains("already exists")
            ));
            assert_eq!(
                std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
                before,
                "a conflicting save must leave both profiles intact"
            );
        }

        store
            .save_provider(
                &saved.revision,
                Some("local"),
                &provider_input("local"),
                None,
            )
            .unwrap();
    }

    // Given: temporary files left by a save that was cut off, one under the name this store
    //        used to take for every save
    // When: a save is made
    // Then: it succeeds and does not touch the leftovers
    #[test]
    fn a_leftover_temporary_file_does_not_stop_a_save() {
        let dir = tempfile::tempdir().unwrap();
        let temporary = format!("{CONFIG_FILE}.tmp");
        std::fs::write(dir.path().join(&temporary), "left").unwrap();
        let store = store(dir.path());
        let empty = store.revision().unwrap();
        store.save_document(&empty, "version = 2\n", None).unwrap();
        store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&temporary)).unwrap(),
            "left"
        );
    }

    // Given: temporary files of the first two names a process would take
    // When: a temporary file is made
    // Then: the taken names are skipped and the leftovers are not opened
    #[test]
    fn a_taken_temporary_name_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE);
        let named = |n: u64| format!("{CONFIG_FILE}.{}-{n}.tmp", std::process::id());
        for n in 0..2 {
            std::fs::write(dir.path().join(named(n)), "left").unwrap();
        }
        let counter = std::sync::atomic::AtomicU64::new(0);
        let (_file, temporary) = create_temporary(&path, &counter).unwrap();
        assert_eq!(temporary, dir.path().join(named(2)));
        for n in 0..2 {
            assert_eq!(
                std::fs::read_to_string(dir.path().join(named(n))).unwrap(),
                "left"
            );
        }
    }

    // Given: an included path that is not a regular file (it is a directory)
    // When: typed saves are made
    // Then: they stop with a refusal before writing, as the configuration crate's own
    //       load does, instead of checking the file without the layers the core loads
    #[test]
    fn typed_saves_stop_when_an_included_file_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        std::fs::write(store.path(), "include = ['extra.toml']\nversion = 3\n").unwrap();
        let saved = store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        let before = std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap();
        std::fs::create_dir(dir.path().join("extra.toml")).unwrap();
        assert!(matches!(
            store.save_provider(&saved.revision, None, &provider_input("other"), None),
            Err(SaveError::Invalid(_))
        ));
        assert!(matches!(
            store.delete_provider(&saved.revision, "local"),
            Err(SaveError::Invalid(_))
        ));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(CONFIG_FILE)).unwrap(),
            before
        );
        assert_eq!(files_of(dir.path()), [CONFIG_FILE, "extra.toml"]);
    }

    // Given: a main file without an include list
    // When: a save adds, changes or removes the list without a verified local human, and with one
    // Then: the first three are refused and leave the file as it was; the verified save is written
    #[test]
    fn the_include_list_changes_only_through_a_verified_local_human() {
        for typed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = store(dir.path());
            let plain = "version = 3\n";
            let listed = "include = ['/does/not/exist.toml']\nversion = 3\n";
            let other = "include = ['/does/not/exist-either.toml']\nversion = 3\n";
            std::fs::write(store.path(), plain).unwrap();
            assert!(matches!(
                save_as(&store, typed, listed, None),
                Err(SaveError::IncludeList)
            ));
            assert_eq!(store.read().unwrap(), plain.as_bytes());
            let (proof, _lease) = local_proof();
            save_as(&store, typed, listed, Some(&proof)).unwrap();
            assert!(matches!(
                save_as(&store, typed, other, None),
                Err(SaveError::IncludeList)
            ));
            assert!(matches!(
                save_as(&store, typed, plain, None),
                Err(SaveError::IncludeList)
            ));
            assert_eq!(store.read().unwrap(), listed.as_bytes());
            // The same list is not a change.
            let same = format!("{listed}[core]\nidle_grace_secs = 9\n");
            save_as(&store, typed, &same, None).unwrap();
        }
    }

    // Given: an old config.d that nothing names, then one that is named, and a missing include
    // Then: the notices say so (names only, bounded), and vanish when nothing is left to say
    #[test]
    fn include_notices_appear_and_clear() {
        let dir = tempfile::tempdir().unwrap();
        let options = LoadOptions {
            user_config_dir: Some(dir.path().to_path_buf()),
            read_env: false,
            ..LoadOptions::default()
        };
        std::fs::create_dir(dir.path().join("config.d")).unwrap();
        std::fs::write(dir.path().join("config.d/a.toml"), "SECRET = [\n").unwrap();
        let plain = "version = 3\n";
        let notices = notices_for_includes(&options, plain);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("config.d") && notices[0].contains("a.toml"));
        assert!(!notices[0].contains("SECRET"));
        assert!(
            notices_for_includes(&options, "include = ['config.d/*.toml']\nversion = 3\n")
                .is_empty()
        );
        // The step comes before the file names and fits whole in the bound, whatever the names.
        let long = "x".repeat(120);
        for index in 0..3 {
            std::fs::write(dir.path().join(format!("config.d/{long}{index}.toml")), "").unwrap();
        }
        let partial =
            notices_for_includes(&options, "include = ['config.d/a.toml']\nversion = 3\n");
        assert_eq!(partial.len(), 1, "{partial:?}");
        assert!(
            partial[0].starts_with("Add \"config.d/*.toml\" to the existing include list"),
            "{partial:?}"
        );
        assert!(!partial[0].contains("at the top"), "{partial:?}");
        assert!(partial[0].len() <= MAX_INCLUDE_NOTICE_BYTES);
        let fresh = notices_for_includes(&options, plain);
        assert!(
            fresh[0].starts_with("Add include = [\"config.d/*.toml\"] at the top of config.toml"),
            "{fresh:?}"
        );
        let missing = notices_for_includes(
            &options,
            "include = ['gone.toml', 'config.d/*.toml']\nversion = 3\n",
        );
        assert_eq!(missing.len(), 1, "{missing:?}");
        assert!(missing[0].contains("gone.toml"));
    }

    // Given: a role profile that an included file defines
    // Then: the screens' edits of that name are refused, other names and `default` pass
    #[test]
    fn a_role_profile_an_included_file_defines_is_not_edited_here() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let main = "include = ['work.toml']\nversion = 3\n";
        std::fs::write(store.path(), main).unwrap();
        std::fs::write(
            dir.path().join("work.toml"),
            "[role_profiles.work.routing.routes]\nworker = [{ profile = 'local' }]\n",
        )
        .unwrap();
        let refused = store.refuse_included_profiles(main, &["work".into()]);
        assert!(
            matches!(refused, Err(SaveError::Invalid(ref m)) if m.contains("work.toml")),
            "{refused:?}"
        );
        store
            .refuse_included_profiles(main, &["mine".into(), config::DEFAULT_ROLE_PROFILE.into()])
            .unwrap();
    }

    // Given: an included file outside the directory, valid only together with the main file
    // When: a typed save is made
    // Then: it is written to the main file only, and the included file is not touched
    #[test]
    fn a_typed_save_reads_an_external_included_file_and_never_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let file = external.path().join("work.toml");
        let text = "[pull_requests]\nstable_poll_seconds = 900\n";
        std::fs::write(&file, text).unwrap();
        let store = store(dir.path());
        std::fs::write(
            store.path(),
            format!(
                "include = ['{}']\nversion = 3\n[pull_requests]\npending_poll_seconds = 600\n",
                file.display()
            ),
        )
        .unwrap();
        let saved = store
            .save_provider(
                &store.revision().unwrap(),
                None,
                &provider_input("local"),
                None,
            )
            .unwrap();
        assert!(store.read().unwrap().windows(5).any(|w| w == b"local"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
        let _ = saved;
    }

    // Given: an included file that is not valid TOML and holds a value that looks like nothing known
    // When: a typed save and a whole-file save are refused because of it
    // Then: the reason names the file and the place, and the value is nowhere in it
    #[test]
    fn a_refusal_over_an_included_file_does_not_carry_its_text() {
        const DUMMY: &str = "dummy-secret-value-42";
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        std::fs::write(store.path(), "include = ['bad.toml']\nversion = 3\n").unwrap();
        std::fs::write(
            dir.path().join("bad.toml"),
            format!("token = \"{DUMMY}\"\n{DUMMY} = [\n"),
        )
        .unwrap();
        let revision = store.revision().unwrap();
        let results = [
            store
                .save_provider(&revision, None, &provider_input("local"), None)
                .map(|_| ()),
            store
                .save_document(
                    &revision,
                    "include = ['bad.toml']\nversion = 3\n# edit\n",
                    None,
                )
                .map(|_| ()),
        ];
        for result in results {
            let Err(SaveError::Invalid(message)) = result else {
                panic!("expected a refusal, got {result:?}");
            };
            assert!(!message.contains(DUMMY), "{message}");
            assert!(message.contains("bad.toml"), "{message}");
        }
    }
    // Given: an included file that parses but holds a value the configuration rejects
    // When: a typed save and a whole-file save are refused because of it
    // Then: the reason names the key and the kind, and the value is nowhere in it
    #[test]
    fn a_refusal_over_a_bad_value_in_an_included_file_names_the_key_not_the_value() {
        const DUMMY: &str = "dummy-secret-value-42";
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        std::fs::write(store.path(), "include = ['bad.toml']\nversion = 3\n").unwrap();
        std::fs::write(
            dir.path().join("bad.toml"),
            format!("[compaction.idle]\ndelay = \"{DUMMY}\"\n"),
        )
        .unwrap();
        let revision = store.revision().unwrap();
        let results = [
            store
                .save_provider(&revision, None, &provider_input("local"), None)
                .map(|_| ()),
            store
                .save_document(
                    &revision,
                    "include = ['bad.toml']\nversion = 3\n# edit\n",
                    None,
                )
                .map(|_| ()),
        ];
        for result in results {
            let Err(SaveError::Invalid(message)) = result else {
                panic!("expected a refusal, got {result:?}");
            };
            assert!(!message.contains(DUMMY), "{message}");
            assert!(message.contains("compaction.idle"), "{message}");
        }
    }
    // Given: an included file whose provider fails the model kind check
    // When: a typed save and a whole-file save are refused because of it
    // Then: the reason names the key and the kind, and no provider or model name of the file
    #[test]
    fn a_model_kind_refusal_over_an_included_file_does_not_name_its_provider_or_model() {
        const PROVIDER: &str = "dummy-provider-42";
        const MODEL: &str = "dummy-model-42";
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        std::fs::write(store.path(), "include = ['kinds.toml']\nversion = 3\n").unwrap();
        std::fs::write(
            dir.path().join("kinds.toml"),
            format!(
                "[providers.{PROVIDER}]\ntype = \"openai-codex\"\nmodels = [{{ id = \"{MODEL}\", enabled = true, kind = \"image_generation\" }}]\ndefault_model = \"{MODEL}\"\n"
            ),
        )
        .unwrap();
        let revision = store.revision().unwrap();
        let results = [
            store
                .save_provider(&revision, None, &provider_input("local"), None)
                .map(|_| ()),
            store
                .save_document(
                    &revision,
                    "include = ['kinds.toml']\nversion = 3\n# edit\n",
                    None,
                )
                .map(|_| ()),
        ];
        for result in results {
            let Err(SaveError::Invalid(message)) = result else {
                panic!("expected a refusal, got {result:?}");
            };
            assert!(!message.contains(PROVIDER), "{message}");
            assert!(!message.contains(MODEL), "{message}");
            assert!(
                message.contains("providers.<name>.default_model"),
                "{message}"
            );
        }
    }
}
