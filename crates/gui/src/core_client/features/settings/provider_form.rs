//! The form that adds a provider or edits one, laid out as the legacy Providers tab: what the
//! user types, and the typed `ProviderInput` it becomes. The form holds no secret: a
//! credential is the name of an environment variable or a keychain entry, never the key
//! itself, so nothing to hide reaches the screen, the command or a log.
use crate::model::provider_defaults::{NewProvider, NewProviderDefaults};
use crate::theme::{
    icons,
    text::muted,
    tokens::*,
    widgets::{accessible, ghost, icon_button, info_mark, status_dot},
};
use egui::vec2;
use workbench_protocol::ids::OperationId;
use workbench_protocol::namespaces::auth::{LoginMethod, SecretValue};
use workbench_protocol::namespaces::settings::{
    CredentialRef, MAX_CONTEXT_OVERRIDE, ModelInput, ModelKind, ModelView, OpenaiCompatibleKind,
    ProviderDraft, ProviderInput, ProviderKind, ProviderModelCandidates, ProviderView,
    SettingsRevision, SubscriptionKind,
};

/// The kinds of provider the core's `save_provider` can write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormKind {
    /// An endpoint the user names, speaking the OpenAI or the Anthropic API.
    Custom,
    Openai,
    Openrouter,
    ClaudeApi,
    Kimi,
    OpencodeGo,
    Neuralwatt,
    Codex,
    ClaudeSubscription,
    Cursor,
}

const KEYRING_SERVICE: &str = "evorch";

/// The API a Custom endpoint speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApiFormat {
    OpenAi,
    Anthropic,
}

impl ApiFormat {
    fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "OpenAI API compatible",
            Self::Anthropic => "Anthropic API compatible",
        }
    }

    fn base_url_example(self) -> &'static str {
        match self {
            Self::OpenAi => "e.g. https://llm.example.com/v1",
            Self::Anthropic => "e.g. https://api.anthropic.com/v1",
        }
    }
}

/// Where the credential of a form that names one is kept, as far as a model fetch of the draft
/// can tell: a key typed into the form, a keychain entry the user named, or an environment
/// variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CredentialMode {
    /// A keychain entry whose account the core picks on save, with the key typed into the form.
    TypedKey,
    /// A keychain entry the user named: its key is added after the save.
    NamedKeyring,
    Env,
}

/// The API key typed into a form that is not saved yet. It lives only in the form: it is not
/// printed (`Debug`), and it is dropped with the form.
#[derive(Clone, PartialEq, Eq, Default)]
pub(super) struct DraftKey(String);

impl std::fmt::Debug for DraftKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DraftKey(<redacted>)")
    }
}

impl DraftKey {
    pub(super) fn is_blank(&self) -> bool {
        self.0.trim().is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    pub(super) fn text_mut(&mut self) -> &mut String {
        &mut self.0
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn secret(&self) -> SecretValue {
        SecretValue::new(self.0.clone())
    }
}

/// Whether `url` is where the Claude API entry of the Add menu points, as the template or as the
/// profile default writes it.
fn is_claude_default_url(url: &str) -> bool {
    matches!(
        url.trim().trim_end_matches('/'),
        "https://api.anthropic.com" | "https://api.anthropic.com/v1"
    )
}

/// The warning under the Keyring account of a new or duplicated provider whose service and
/// account another provider already refers to.
pub(super) const KEYRING_TAKEN_WARNING: &str =
    "Another provider already uses this keyring account.";

fn keyring_taken_warning(ui: &mut egui::Ui) {
    crate::theme::widgets::reason_label(ui, palette().WARNING_FG, KEYRING_TAKEN_WARNING);
}

/// What the Max concurrent requests field is for, as its help text and tooltip.
const MAX_CONCURRENT_HELP: &str =
    "The most inference requests sent to this provider at once. Leave empty for no limit.";

/// Why the Max concurrent requests field refuses its text.
pub(super) const MAX_CONCURRENT_REASON: &str =
    "Enter a whole number from 1 to 4294967295, or leave it empty for no limit.";

impl FormKind {
    /// The name of the kind in the Add menu.
    pub(super) const fn menu_title(self) -> &'static str {
        match self {
            Self::Custom => "Custom",
            Self::Openai => "OpenAI",
            Self::Openrouter => "OpenRouter",
            Self::ClaudeApi => "Claude API",
            Self::Kimi => "Kimi",
            Self::OpencodeGo => "OpenCode Go",
            Self::Neuralwatt => "Neuralwatt",
            Self::Codex => "Codex",
            Self::ClaudeSubscription => "Claude",
            Self::Cursor => "Cursor",
        }
    }

    /// The line under it.
    pub(super) const fn menu_hint(self) -> &'static str {
        match self {
            Self::Custom => "OpenAI- or Anthropic-compatible endpoint",
            Self::Openai => "OpenAI API key \u{b7} pay as you go",
            Self::Openrouter => "OpenRouter API key \u{b7} pay as you go",
            Self::ClaudeApi => "Anthropic API key \u{b7} pay as you go",
            Self::Kimi => "Kimi subscription key",
            Self::OpencodeGo => "Go plan API key",
            Self::Neuralwatt => "Neuralwatt API key \u{b7} search",
            Self::Codex => "ChatGPT plan \u{b7} browser sign-in",
            Self::ClaudeSubscription => "Claude plan \u{b7} browser sign-in",
            Self::Cursor => "Browser sign-in or user API key",
        }
    }

    /// The browser sign-in the kind uses; the others keep an API key.
    pub(super) const fn login(self) -> Option<LoginMethod> {
        match self {
            Self::Codex => Some(LoginMethod::Codex),
            Self::ClaudeSubscription => Some(LoginMethod::ClaudeAgentSdk),
            Self::Cursor => Some(LoginMethod::Cursor),
            Self::Custom
            | Self::Openai
            | Self::Openrouter
            | Self::ClaudeApi
            | Self::Kimi
            | Self::OpencodeGo
            | Self::Neuralwatt => None,
        }
    }

    /// The sign-in a new provider of the kind can make before it is saved (the core keeps it until
    /// the save or a discard); the other kinds sign in after they are saved, or keep a key.
    pub(super) const fn draft_sign_in(self) -> Option<LoginMethod> {
        match self {
            Self::ClaudeSubscription => Some(LoginMethod::ClaudeAgentSdk),
            Self::Codex => Some(LoginMethod::Codex),
            _ => None,
        }
    }

    pub(super) const fn new_provider(self) -> NewProvider {
        match self {
            Self::Custom => NewProvider::OpenaiCompatible,
            Self::Openai => NewProvider::Openai,
            Self::Openrouter => NewProvider::Openrouter,
            Self::ClaudeApi => NewProvider::ClaudeApi,
            Self::Kimi => NewProvider::Kimi,
            Self::OpencodeGo => NewProvider::OpencodeGo,
            Self::Neuralwatt => NewProvider::Neuralwatt,
            Self::Codex => NewProvider::Codex,
            Self::ClaudeSubscription => NewProvider::ClaudeSubscription,
            Self::Cursor => NewProvider::Cursor,
        }
    }

    /// Whether the credential is an environment variable or a keychain entry the user names
    /// (otherwise it is the keychain account that holds the login).
    pub(super) const fn names_credential(self) -> bool {
        matches!(
            self,
            Self::Custom
                | Self::Openai
                | Self::Openrouter
                | Self::ClaudeApi
                | Self::Kimi
                | Self::OpencodeGo
                | Self::Neuralwatt
        )
    }

    pub(super) const fn has_excluded_models(self) -> bool {
        !matches!(self, Self::Codex)
    }

    /// Whether the kind has a quota the footer can show.
    pub(super) const fn quota_supported(self) -> bool {
        !matches!(self, Self::Custom | Self::Openai | Self::ClaudeApi)
    }
}

/// Why Fetch models cannot run now, as its disabled button says.
pub(super) const FETCH_UNAVAILABLE: &str =
    "Models are fetched only for a provider with current saved settings.";

/// What the empty Keyring account of a new provider says it will be.
const ACCOUNT_ON_SAVE: &str = "Assigned automatically on save";

/// Why a save is refused while the key to store with the provider is not typed.
pub(super) const TYPED_KEY_MISSING: &str = "Enter the API key.";

/// Why Fetch models waits, for a new provider that signs in before it is saved.
pub(super) const SIGN_IN_FIRST: &str = "Sign in first";

/// Why Fetch models cannot ask a new provider before it is saved.
pub(super) const DRAFT_NEEDS_ADDRESS: &str =
    "Enter a name, a base URL and the API key to fetch models.";

/// Why a save is refused while an excluded model ID is typed but not added.
pub(super) const EXCLUDE_PENDING: &str =
    "Add the typed excluded model ID with + or Enter, or clear it.";

/// Why a save is refused while a model ID is typed but not added.
pub(super) const MODEL_PENDING: &str = "Add the typed model ID with + or Enter, or clear it.";

/// What the excluded models can be picked from: the models the last fetch of the provider found.
pub(super) enum ExcludeChoices<'a> {
    Fetched(&'a ProviderModelCandidates),
    Fetching,
    /// The provider does not list its models.
    Unlisted,
    /// Nothing was fetched, or the fetch failed; `can_fetch` says whether Fetch models runs now.
    NotFetched {
        can_fetch: bool,
    },
}

impl ExcludeChoices<'_> {
    /// The name the list gives `id`, else the id itself.
    pub(super) fn name_of<'b>(&'b self, id: &'b str) -> &'b str {
        let Self::Fetched(found) = self else {
            return id;
        };
        found
            .details
            .iter()
            .find(|model| model.id == id)
            .and_then(|model| model.display_name.as_deref())
            .unwrap_or(id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ModelRow {
    pub id: String,
    pub enabled: bool,
    pub kind: ModelKind,
    /// The kind the model had when the form was opened (the one its id implies, for a new
    /// model): only a kind the user changed is sent, so a kind the file leaves implicit stays so.
    original_kind: ModelKind,
    /// The context window override as typed: empty for none, `400000` or `400k`.
    pub context: String,
}

fn inferred_kind(id: &str) -> ModelKind {
    ModelKind::infer(id)
}

/// A context window as the table shows it: `400k` when it is a whole number of thousands.
fn context_text(window: Option<u64>) -> String {
    match window {
        None => String::new(),
        Some(window) if window % 1000 == 0 => format!("{}k", window / 1000),
        Some(window) => window.to_string(),
    }
}

fn parse_context(text: &str) -> Option<Result<u64, ()>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (digits, scale) = match text.chars().last() {
        Some('k' | 'K') => (&text[..text.len() - 1], 1000),
        Some('m' | 'M') => (&text[..text.len() - 1], 1_000_000),
        _ => (text, 1),
    };
    Some(
        digits
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_mul(scale))
            .filter(|n| (1..=MAX_CONTEXT_OVERRIDE).contains(n))
            .ok_or(()),
    )
}

impl ModelRow {
    pub(super) fn new(id: String) -> Self {
        let kind = inferred_kind(&id);
        Self {
            id,
            enabled: true,
            kind,
            original_kind: kind,
            context: String::new(),
        }
    }

    fn from_view(model: &ModelView) -> Self {
        Self {
            id: model.id.clone(),
            enabled: model.enabled,
            kind: model.kind,
            original_kind: model.kind,
            context: context_text(model.context_override),
        }
    }
}

fn kind_label(kind: ModelKind) -> &'static str {
    match kind {
        ModelKind::Chat => "Chat",
        ModelKind::ImageGeneration => "Image",
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderForm {
    /// The profile being edited (a rename replaces it); `None` adds a new one.
    pub original: Option<String>,
    pub kind: FormKind,
    /// The form was opened by the Add menu (not from a saved provider, not a copy of one). Only
    /// such a form fixes the address of OpenAI, lets Custom pick its API format and takes a key
    /// that is saved with the provider.
    pub fresh: bool,
    /// The API a Custom endpoint speaks; the other kinds have one.
    pub api_format: ApiFormat,
    /// The key typed for a provider that is not saved yet (see [`Self::is_typed_key`]).
    pub api_key: DraftKey,
    /// How many times the key or what it is checked against was changed: a fetch made before is
    /// not the fetch of the form as it is.
    pub key_edits: u64,
    /// OpenRouter only: the Management key typed for the provider. Like `api_key` it lives only in
    /// the form; it is stored when the form is saved.
    pub management_key: DraftKey,
    /// OpenRouter only: the Management key reference the provider has, kept as it is unless the
    /// form removes it or a key typed in `management_key` replaces it.
    pub management_credential: Option<CredentialRef>,
    pub name: String,
    pub base_url: String,
    /// For the kinds that name their credential: an environment variable (`true`) or a
    /// keychain entry.
    pub env_credential: bool,
    pub env_var: String,
    pub keyring_service: String,
    /// The keychain account: the credential's for a named keychain entry, the login's for
    /// the subscription kinds.
    pub account: String,
    pub models: Vec<ModelRow>,
    pub new_model: String,
    /// Model ids to leave out, in the order they were picked, each once.
    pub excluded: Vec<String>,
    /// The id typed to leave out by hand, before it is added to `excluded`.
    pub new_excluded: String,
    pub default_model: String,
    /// Whether the footer shows the quota of the provider (only a kind with a quota has the switch).
    pub show_quota: bool,
    /// Custom (OpenAI format) only: whether the endpoint accepts the `service_tier` Fast sends, so
    /// Routing and the model picker offer Fast.
    pub supports_fast: bool,
    /// The cap on inference requests in flight at once, as typed: empty for no limit.
    pub max_concurrent: String,
    /// The quota used (in percent) that stops new runs, as typed: empty for none.
    pub stop_percent: String,
    /// The balance (in whole dollars) below which new runs stop, as typed: empty for none.
    pub stop_balance: String,
    /// The balance rule the saved provider has, in whole dollars (none for a new one): what a save
    /// sends while the field is off, whatever was typed in it before.
    pub saved_stop_balance: Option<u32>,
    /// Whether the balance rule could not be judged when the form was last drawn, so its field is
    /// off and the typed text is not what the save sends.
    pub balance_unjudged: bool,
    /// Whether the quota of the saved provider `original` names is fetched, as the core reported
    /// when the form was opened from it. A form that saves a new provider does not use it.
    pub source_quota_fetched: Option<bool>,
    /// The revision of the settings the form was opened from; a save quotes this one, not the
    /// newest, so a change made since is refused instead of overwritten.
    pub based_on: Option<SettingsRevision>,
    /// The form was saved and waits for the snapshot that holds the write (`based_on` is the
    /// revision it wrote). It is not counted as edited meanwhile, and is opened again from that
    /// snapshot.
    pub saved: bool,
    /// The provider was deleted elsewhere while the form held edits: the form is kept (it is
    /// not saved over the missing provider) until it is discarded or kept as a new provider.
    pub deleted: bool,
    /// Tells this form from the ones opened before and after it.
    pub serial: u64,
    /// The sign-in the core keeps for this form (a kind that signs in before it is saved): what
    /// the fetch of models and the save name. It is not a setting; the auth feature owns it.
    pub signed_in: Option<OperationId>,
    pub error: Option<String>,
}

/// What the form writes beside the connection and the models: the quota switch, the cap on
/// requests, the stop rules, the Management key reference and the Fast switch.
#[derive(Debug, Clone, Default)]
struct Written {
    supports_fast: bool,
    show_quota: Option<bool>,
    max_concurrent_requests: Option<u32>,
    stop_at_quota_used_percent: Option<u8>,
    stop_below_balance_usd: Option<u32>,
    management_credential: Option<CredentialRef>,
}

/// What the user did with the form this frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormAction {
    Save,
    Cancel,
}

/// A line of the form that shows a value the user cannot change.
fn fixed_line(ui: &mut egui::Ui, label: &str, value: &str) {
    let width = ui.available_width();
    let label = ui.label(label);
    let mut shown = value.to_owned();
    ui.add(
        egui::TextEdit::singleline(&mut shown)
            .desired_width(width)
            .interactive(false)
            .background_color(palette().INPUT),
    )
    .labelled_by(label.id)
    .on_hover_text("Fixed for this provider.");
}

fn labelled_line(ui: &mut egui::Ui, label: &str, value: &mut String, hint: Option<&str>) {
    let width = ui.available_width();
    let label = ui.label(label);
    let mut edit = egui::TextEdit::singleline(value)
        .desired_width(width)
        .background_color(palette().INPUT);
    if let Some(hint) = hint {
        edit = edit.hint_text(hint);
    }
    ui.add(edit).labelled_by(label.id);
}

impl ProviderForm {
    pub(super) fn new(kind: FormKind, defaults: NewProviderDefaults) -> Self {
        Self {
            original: None,
            kind,
            fresh: false,
            api_format: if kind == FormKind::ClaudeApi {
                ApiFormat::Anthropic
            } else {
                ApiFormat::OpenAi
            },
            api_key: DraftKey::default(),
            key_edits: 0,
            management_key: DraftKey::default(),
            management_credential: None,
            account: defaults.name.clone(),
            name: defaults.name,
            base_url: defaults.base_url,
            env_credential: defaults.credential_env.is_some(),
            env_var: defaults.credential_env.unwrap_or_default(),
            keyring_service: KEYRING_SERVICE.to_owned(),
            models: defaults.models.into_iter().map(ModelRow::new).collect(),
            new_model: String::new(),
            excluded: Vec::new(),
            new_excluded: String::new(),
            default_model: defaults.default_model,
            show_quota: true,
            supports_fast: false,
            max_concurrent: String::new(),
            stop_percent: String::new(),
            stop_balance: String::new(),
            saved_stop_balance: None,
            balance_unjudged: false,
            source_quota_fetched: None,
            based_on: None,
            saved: false,
            deleted: false,
            serial: 0,
            signed_in: None,
            error: None,
        }
    }

    /// Whether the user typed anything into the form: it differs from the form its source (the
    /// provider as the snapshot has it, or the defaults of a new one) would open as.
    pub(super) fn edited_from(&self, source: &Self) -> bool {
        (
            self.kind,
            &self.name,
            &self.base_url,
            self.env_credential,
            &self.env_var,
            &self.keyring_service,
            &self.account,
            &self.models,
            &self.new_model,
            (&self.excluded, &self.new_excluded),
            &self.default_model,
            (
                self.show_quota,
                &self.max_concurrent,
                (&self.stop_percent, &self.stop_balance),
                self.api_format,
                &self.api_key,
                (&self.management_key, &self.management_credential),
                self.supports_fast,
                // A sign-in the core keeps for the form is something the person made.
                self.signed_in.is_some(),
            ),
        ) != (
            source.kind,
            &source.name,
            &source.base_url,
            source.env_credential,
            &source.env_var,
            &source.keyring_service,
            &source.account,
            &source.models,
            &source.new_model,
            (&source.excluded, &source.new_excluded),
            &source.default_model,
            (
                source.show_quota,
                &source.max_concurrent,
                (&source.stop_percent, &source.stop_balance),
                source.api_format,
                &source.api_key,
                (&source.management_key, &source.management_credential),
                source.supports_fast,
                source.signed_in.is_some(),
            ),
        )
    }

    /// Draw the Connection fields: what names the provider and where its credential is kept.
    /// The Account card holds the credential itself; nothing secret is typed here.
    pub(super) fn draw_connection(
        &mut self,
        ui: &mut egui::Ui,
        name_locked: bool,
        hide_account: bool,
        providers: &[ProviderView],
    ) {
        let previous_name = self.name.clone();
        ui.add_enabled_ui(!name_locked, |ui| {
            labelled_line(ui, "Name", &mut self.name, None);
        });
        if name_locked {
            ui.label(crate::theme::text::muted(
                "The name cannot change while this provider is signing in.",
            ));
        }
        // An edited provider keeps its account: following the rename would leave its stored
        // sign-in behind under the old account. A form opened by the Add menu for an API key
        // provider leaves it empty: the core names the account when the key is saved.
        if self.original.is_none()
            && !(self.fresh && self.kind.names_credential())
            && self.account == previous_name
        {
            self.account.clone_from(&self.name);
        }
        if self.kind == FormKind::Custom {
            self.draw_api_format(ui);
        }
        if matches!(self.kind, FormKind::Openai | FormKind::Openrouter) {
            fixed_line(ui, "Base URL", &self.base_url);
        } else if self.kind != FormKind::Codex {
            // Codex always sends to the one Sign in with ChatGPT endpoint; it has no address.
            let hint = (self.kind == FormKind::Custom).then(|| self.api_format.base_url_example());
            labelled_line(ui, "Base URL", &mut self.base_url, hint);
        }
        let taken = self.keyring_taken(providers);
        if self.kind.names_credential() {
            ui.horizontal(|ui| {
                ui.label("Credential");
                ui.selectable_value(&mut self.env_credential, false, "Stored");
                ui.selectable_value(&mut self.env_credential, true, "Env var");
            });
            if self.env_credential {
                labelled_line(
                    ui,
                    "API key env var",
                    &mut self.env_var,
                    Some("e.g. OPENAI_API_KEY"),
                );
            } else {
                self.draw_keyring_advanced(ui, taken);
            }
        } else if !hide_account {
            let label = if self.kind == FormKind::Codex {
                "Account"
            } else {
                "Credential account"
            };
            labelled_line(ui, label, &mut self.account, None);
            if taken {
                keyring_taken_warning(ui);
            }
        }
        self.drop_key_unless_typed();
    }

    /// The API a Custom endpoint speaks: chosen on a new form, only shown on a saved one.
    fn draw_api_format(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("API format");
            if self.fresh {
                for format in [ApiFormat::OpenAi, ApiFormat::Anthropic] {
                    ui.selectable_value(&mut self.api_format, format, format.label());
                }
            } else {
                ui.label(muted(self.api_format.label()));
            }
        });
    }

    /// Whether the key typed into the form is the credential of this provider: a new form of an
    /// API key kind whose credential is stored under an account the person did not name.
    pub(super) fn is_typed_key(&self) -> bool {
        self.fresh
            && self.kind.names_credential()
            && !self.env_credential
            && self.account.trim().is_empty()
    }

    /// Where the credential is kept, for a kind that names one.
    pub(super) fn credential_mode(&self) -> Option<CredentialMode> {
        self.kind.names_credential().then(|| {
            if self.env_credential {
                CredentialMode::Env
            } else if self.account.trim().is_empty() {
                CredentialMode::TypedKey
            } else {
                CredentialMode::NamedKeyring
            }
        })
    }

    /// A key typed for a form that no longer saves one is dropped, so it cannot come back with
    /// the form's next change of mind.
    fn drop_key_unless_typed(&mut self) {
        if !self.is_typed_key() && !self.api_key.is_empty() {
            self.api_key.clear();
            self.key_edits += 1;
        }
    }

    /// The key to save with the provider, when the form saves one.
    pub(super) fn key_to_save(&self) -> Option<SecretValue> {
        (self.is_typed_key() && !self.api_key.is_blank()).then(|| self.api_key.secret())
    }

    /// The Management key to save with the provider, when one is typed.
    pub(super) fn management_key_to_save(&self) -> Option<SecretValue> {
        (self.kind == FormKind::Openrouter && !self.management_key.is_blank())
            .then(|| self.management_key.secret())
    }

    /// The Management key reference the form writes: a typed key names a keychain account the
    /// core picks on save, else the reference the provider has stays (or goes, once removed).
    fn management_input(&self) -> Option<CredentialRef> {
        if self.kind != FormKind::Openrouter {
            return None;
        }
        if !self.management_key.is_blank() {
            return Some(CredentialRef::Keyring {
                service: KEYRING_SERVICE.to_owned(),
                account: String::new(),
            });
        }
        self.management_credential.clone()
    }

    /// Why Fetch models cannot ask this form's provider yet, or `None` when it can: the address
    /// and the key are in.
    pub(super) fn draft_fetch_missing(&self) -> Option<&'static str> {
        if self.kind.draft_sign_in().is_some() {
            // The models come from the sign-in the core keeps, not from an address and a key.
            return self.signed_in.is_none().then_some(SIGN_IN_FIRST);
        }
        if !self.is_typed_key() {
            return Some(FETCH_UNAVAILABLE);
        }
        if self.name.trim().is_empty() || self.base_url.trim().is_empty() {
            return Some(DRAFT_NEEDS_ADDRESS);
        }
        self.api_key.is_blank().then_some(DRAFT_NEEDS_ADDRESS)
    }

    /// What the core is told of a form that signs in before it is saved: only enough to judge
    /// the sign-in (the kind and the name); the models come from the sign-in itself. None while
    /// the name is missing, or the address of a kind that has one.
    pub(super) fn sign_in_input(&self) -> Option<ProviderInput> {
        let method = self.kind.draft_sign_in()?;
        let name = self.name.trim().to_owned();
        let base_url = self.base_url.trim().to_owned();
        if name.is_empty() {
            return None;
        }
        if method == LoginMethod::Codex {
            // The core picks the account a Codex sign-in is saved under: the name stands in
            // for the one typed, which may be empty or too long to be sent.
            return Some(ProviderInput::Codex {
                account: name.clone(),
                name,
                base_url,
                models: Vec::new(),
                default_model: String::new(),
                show_quota: None,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
            });
        }
        if base_url.is_empty() {
            return None;
        }
        let account = match self.account.trim() {
            "" => name.clone(),
            account => account.to_owned(),
        };
        Some(ProviderInput::Subscription {
            name,
            kind: SubscriptionKind::AnthropicSubscription,
            account,
            base_url,
            models: Vec::new(),
            excluded_models: Vec::new(),
            default_model: String::new(),
            show_quota: None,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
        })
    }

    /// The provider and key a fetch before the save asks with.
    pub(super) fn draft_fetch(&self) -> Option<ProviderDraft> {
        if self.draft_fetch_missing().is_some() {
            return None;
        }
        let credential = CredentialRef::Keyring {
            service: self.keyring_service.trim().to_owned(),
            account: String::new(),
        };
        let input = self.api_input(
            self.name.trim().to_owned(),
            self.base_url.trim().to_owned(),
            credential,
            Vec::new(),
            Vec::new(),
            String::new(),
            Written::default(),
        );
        Some(ProviderDraft {
            input,
            api_key: self.api_key.secret(),
        })
    }

    /// The key field of the Account card of a form that saves its key with the provider.
    pub(super) fn draw_typed_key(&mut self, ui: &mut egui::Ui) {
        let entered = !self.api_key.is_blank();
        ui.horizontal(|ui| {
            status_dot(
                ui,
                if entered {
                    palette().SUCCESS
                } else {
                    palette().TEXT_MUTED
                },
            );
            ui.label(crate::theme::text::medium(if entered {
                "Key entered \u{b7} stored on Save"
            } else {
                "No API key entered yet"
            }));
        });
        let id = egui::Id::unique(("provider-typed-key", self.serial));
        let mut output = egui::TextEdit::singleline(self.api_key.text_mut())
            .id(id)
            .password(true)
            .hint_text("Paste API key")
            .desired_width(ui.available_width())
            .background_color(palette().INPUT)
            .show(ui);
        if output.response.changed() {
            self.key_edits += 1;
        }
        // The text edit keeps what was typed in its undo history, so a key dropped from the form
        // would come back with Ctrl+Z: nothing of it is kept there.
        output.state.clear_undoer();
        output.state.store(ui.ctx(), output.response.id);
        ui.add(
            egui::Label::new(muted(
                "The key stays in memory until you save. Discard drops it; nothing is written to the keychain.",
            ))
            .wrap(),
        );
    }

    /// Whether a new or duplicated provider would save a keyring reference (the service and
    /// account `to_input` writes) that one of `providers` already holds. An edited provider
    /// keeps its own entry, and a saved form that waits for its snapshot would only find itself.
    fn keyring_taken(&self, providers: &[ProviderView]) -> bool {
        let service = if self.kind.names_credential() {
            if self.env_credential {
                return false;
            }
            self.keyring_service.trim()
        } else {
            KEYRING_SERVICE
        };
        let account = self.account.trim();
        self.original.is_none()
            && !self.saved
            && !service.is_empty()
            && !account.is_empty()
            && providers.iter().any(|provider| {
                matches!(
                    &provider.credential,
                    CredentialRef::Keyring { service: s, account: a }
                        if s == service && a == account
                )
            })
    }

    /// The service and account of a stored credential, folded under Advanced. The fold is
    /// drawing state only: it is closed while both are filled in, and open while either is
    /// empty, because a save needs both and the empty one must be seen. It is open too while
    /// `taken`: another provider already refers to this service and account, and the warning
    /// under the account must be seen (saving is not blocked).
    fn draw_keyring_advanced(&mut self, ui: &mut egui::Ui, taken: bool) {
        // A new form leaves the account empty on purpose: the core names it when the key is saved.
        let account_missing = self.account.trim().is_empty() && !self.fresh;
        let missing = self.keyring_service.trim().is_empty() || account_missing;
        let response = egui::CollapsingHeader::new("Advanced")
            .id_salt(("provider-keyring-advanced", self.serial))
            .default_open(false)
            .open((missing || taken).then_some(true))
            .show(ui, |ui| {
                labelled_line(ui, "Keyring service", &mut self.keyring_service, None);
                let hint = self.fresh.then_some(ACCOUNT_ON_SAVE);
                labelled_line(ui, "Keyring account", &mut self.account, hint);
                if taken {
                    keyring_taken_warning(ui);
                }
            });
        if response.body_returned.is_none() {
            let account = if self.account.trim().is_empty() && self.fresh {
                ACCOUNT_ON_SAVE
            } else {
                self.account.as_str()
            };
            response.header_response.on_hover_text(format!(
                "Keyring service: {} · account: {account}",
                self.keyring_service
            ));
        }
    }

    /// The models table: On, the id, its kind and context window, the default model (a star)
    /// and removal, with a row to add an id by hand.
    pub(super) fn draw_models(&mut self, ui: &mut egui::Ui) {
        let mut remove = None;
        let mut default = None;
        egui::ScrollArea::horizontal()
            .id_salt("provider-models-scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new("provider-models")
                    .num_columns(6)
                    .spacing(vec2(SP_3, SP_1))
                    .striped(false)
                    .show(ui, |ui| {
                        for title in ["On", "Model", "Kind", "Context", "Default", ""] {
                            ui.label(muted(title));
                        }
                        ui.end_row();
                        for (index, model) in self.models.iter_mut().enumerate() {
                            ui.push_id(index, |ui| {
                                switch(ui, &mut model.enabled, &format!("Enable {}", model.id));
                            });
                            ui.label(egui::RichText::new(&model.id).monospace());
                            egui::ComboBox::from_id_salt(("model-kind", index))
                                .width(72.0)
                                .selected_text(kind_label(model.kind))
                                .show_ui(ui, |ui| {
                                    for kind in [ModelKind::Chat, ModelKind::ImageGeneration] {
                                        ui.selectable_value(
                                            &mut model.kind,
                                            kind,
                                            kind_label(kind),
                                        );
                                    }
                                })
                                .response
                                .widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::Role::ComboBox,
                                        true,
                                        format!("Kind of {}", model.id),
                                    )
                                });
                            let context = ui.add(
                                egui::TextEdit::singleline(&mut model.context)
                                    .hint_text("auto")
                                    .desired_width(64.0)
                                    .background_color(palette().INPUT),
                            );
                            accessible(&context, &format!("Context window of {}", model.id));
                            let is_default = self.default_model == model.id;
                            let chat = model.kind == ModelKind::Chat;
                            let (icon, name) = if is_default {
                                (
                                    icons::filled(ui, icons::STAR).color(palette().WARNING),
                                    format!("Default model: {}", model.id),
                                )
                            } else if chat {
                                (
                                    egui::RichText::new(icons::STAR).color(palette().TEXT_MUTED),
                                    format!("Make {} the default model", model.id),
                                )
                            } else {
                                (
                                    egui::RichText::new(icons::STAR).color(palette().TEXT_MUTED),
                                    format!(
                                        "{} is an image model and cannot be the default",
                                        model.id
                                    ),
                                )
                            };
                            let star = ui.add_enabled(model.enabled && chat, ghost(icon));
                            accessible(&star, &name);
                            if star.on_hover_text(&name).clicked() {
                                default = Some(model.id.clone());
                            }
                            let trash =
                                icon_button(ui, icons::TRASH, &format!("Remove {}", model.id));
                            if trash.clicked() {
                                remove = Some(index);
                            }
                            ui.end_row();
                        }
                    });
            });
        if let Some(id) = default {
            self.default_model = id;
        }
        if let Some(index) = remove {
            let removed = self.models.remove(index);
            if self.default_model == removed.id {
                self.default_model.clear();
            }
        }
        let mut add = false;
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.new_model)
                    .hint_text("Add model ID…")
                    .desired_width((ui.available_width() - 40.0).max(40.0))
                    .background_color(palette().INPUT),
            );
            edit.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Model ID to add")
            });
            let enter = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            add = icon_button(ui, icons::PLUS, "Add model").clicked() || enter;
        });
        if add {
            let id = std::mem::take(&mut self.new_model);
            self.add_model(id.trim());
        }
        if self.error_is_model_pending() {
            if self.new_model.trim().is_empty() {
                self.error = None;
            } else {
                crate::theme::widgets::reason_label(ui, palette().ERROR_FG, MODEL_PENDING);
            }
        }
    }

    /// Adds `id` as an enabled model unless the form has it; the first chat model added becomes
    /// the default when there is none. Returns whether it was added.
    pub(super) fn add_model(&mut self, id: &str) -> bool {
        if id.is_empty() || self.models.iter().any(|model| model.id == id) {
            return false;
        }
        let row = ModelRow::new(id.to_owned());
        if self.default_model.is_empty() && row.kind == ModelKind::Chat {
            self.default_model = row.id.clone();
        }
        self.models.push(row);
        true
    }

    /// Leaves `id` out unless the form already does. Returns whether it was added.
    pub(super) fn exclude(&mut self, id: &str) -> bool {
        if id.is_empty() || self.excluded.iter().any(|excluded| excluded == id) {
            return false;
        }
        self.excluded.push(id.to_owned());
        true
    }

    /// The excluded models by name, each with a way to bring it back; then the fetched models to
    /// pick from (or the way to fetch them), and an ID typed by hand for a model the list lacks.
    /// Returns whether Fetch models was clicked.
    pub(super) fn draw_excluded(
        &mut self,
        ui: &mut egui::Ui,
        choices: &ExcludeChoices<'_>,
    ) -> bool {
        let mut fetch = false;
        let mut restore = None;
        ui.horizontal_wrapped(|ui| {
            if self.excluded.is_empty() {
                ui.label(muted("None"));
            }
            for (index, id) in self.excluded.iter().enumerate() {
                let name = choices.name_of(id);
                egui::Frame::new()
                    .fill(palette().SURFACE)
                    .stroke(egui::Stroke::new(1.0, palette().BORDER))
                    .corner_radius(egui::CornerRadius::same(R_SM))
                    .inner_margin(egui::Margin::symmetric(SP_1 as i8 + 2, 0))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = SP_1;
                        let label = ui.label(name);
                        if name != id {
                            label.on_hover_text(id);
                        }
                        if icon_button(ui, icons::X, &format!("Stop excluding {name}")).clicked() {
                            restore = Some(index);
                        }
                    });
            }
        });
        if let Some(index) = restore {
            self.excluded.remove(index);
        }
        match choices {
            ExcludeChoices::Fetched(found) => {
                let mut picked = None;
                let left: Vec<&String> = found
                    .models
                    .iter()
                    .filter(|id| !self.excluded.contains(id))
                    .collect();
                let any = !left.is_empty();
                let hint = if found.models.is_empty() {
                    "The provider listed no models"
                } else if !any {
                    "Every listed model is excluded"
                } else {
                    "Choose a model to exclude\u{2026}"
                };
                ui.add_enabled_ui(any, |ui| {
                    let enabled = ui.is_enabled();
                    egui::ComboBox::from_id_salt(("exclude-model", self.serial))
                        .width(ui.available_width().min(320.0))
                        .selected_text(muted(hint))
                        .show_ui(ui, |ui| {
                            for id in left {
                                let name = choices.name_of(id);
                                let option = ui.selectable_label(false, name);
                                let option = if name == id.as_str() {
                                    option
                                } else {
                                    option.on_hover_text(id)
                                };
                                if option.clicked() {
                                    picked = Some(id.clone());
                                }
                            }
                        })
                        .response
                        .widget_info(|| {
                            egui::WidgetInfo::labeled(
                                egui::Role::ComboBox,
                                enabled,
                                "Model to exclude",
                            )
                        });
                });
                if let Some(id) = picked {
                    self.exclude(&id);
                }
            }
            ExcludeChoices::Fetching => {
                ui.horizontal(|ui| {
                    crate::theme::widgets::spinner(ui);
                    ui.label(muted("Fetching\u{2026}"));
                });
            }
            // The fetch panel above says why there is no list; only the typed ID is left.
            ExcludeChoices::Unlisted => {}
            ExcludeChoices::NotFetched { can_fetch } => {
                ui.horizontal(|ui| {
                    ui.label(muted("No model list yet."));
                    let button = ui.add_enabled(
                        *can_fetch,
                        egui::Button::new(icons::with_icon(
                            icons::CLOUD_ARROW_DOWN,
                            "Fetch models",
                        )),
                    );
                    accessible(&button, "Fetch models to choose from");
                    fetch = button.on_disabled_hover_text(FETCH_UNAVAILABLE).clicked();
                });
            }
        }
        let mut add = false;
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.new_excluded)
                    .hint_text("Add model ID\u{2026}")
                    .desired_width((ui.available_width() - 40.0).max(40.0))
                    .background_color(palette().INPUT),
            );
            edit.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Model ID to exclude")
            });
            let enter = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            add = icon_button(ui, icons::PLUS, "Exclude model").clicked() || enter;
        });
        if add {
            let id = std::mem::take(&mut self.new_excluded);
            self.exclude(id.trim());
        }
        if self.error_is_exclude_pending() {
            if self.new_excluded.trim().is_empty() {
                self.error = None;
            } else {
                crate::theme::widgets::reason_label(ui, palette().ERROR_FG, EXCLUDE_PENDING);
            }
        }
        fetch
    }

    /// Whether the form error is that an excluded model ID is typed but not added; it is shown
    /// under that field, and goes once the field is empty.
    pub(super) fn error_is_exclude_pending(&self) -> bool {
        self.error.as_deref() == Some(EXCLUDE_PENDING)
    }

    /// Whether the form error is that a model ID is typed but not added.
    pub(super) fn error_is_model_pending(&self) -> bool {
        self.error.as_deref() == Some(MODEL_PENDING)
    }

    /// Whether the form error is the one of the Max concurrent requests field, which is shown
    /// under that field instead of at the end of the form.
    pub(super) fn error_is_request_limit(&self) -> bool {
        self.error.as_deref() == Some(MAX_CONCURRENT_REASON)
    }

    /// The cap on inference requests the provider has in flight at once; every kind has it.
    pub(super) fn draw_request_limit(&mut self, ui: &mut egui::Ui, disabled_reason: Option<&str>) {
        let error = self.error.clone().filter(|_| self.error_is_request_limit());
        request_limit_field(
            ui,
            &mut self.max_concurrent,
            true,
            error.as_deref(),
            disabled_reason,
        );
    }

    /// The footer switch of the provider: shown for a kind that has a quota, with what happens
    /// when it is left alone. `usage_unavailable` says that the saved Codex provider's usage
    /// numbers could not be read; its ChatGPT usage page is offered instead.
    pub(super) fn draw_quota(&mut self, ui: &mut egui::Ui, usage_unavailable: bool) {
        if !self.kind.quota_supported() {
            return;
        }
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label("Show quota in the status bar");
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                switch(ui, &mut self.show_quota, "Show quota in the status bar");
            });
        });
        if usage_unavailable && self.kind == FormKind::Codex {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = crate::theme::tokens::SP_1;
                ui.label(muted("Usage numbers unavailable \u{b7}"));
                crate::panes::provider_widgets::manage_usage_link(ui);
            });
        }
        self.draw_quota_note(ui);
    }

    /// The form for editing `view`, or `None` for a provider the core cannot write back from
    /// this form (an API-key provider of another kind is edited in the settings file).
    pub(super) fn from_view(view: &ProviderView) -> Option<Self> {
        let kind = match view.kind {
            ProviderKind::OpenaiCompatible => FormKind::Custom,
            ProviderKind::Openai => FormKind::Openai,
            ProviderKind::Openrouter => FormKind::Openrouter,
            ProviderKind::Anthropic => FormKind::ClaudeApi,
            ProviderKind::KimiSubscription => FormKind::Kimi,
            ProviderKind::OpencodeGo => FormKind::OpencodeGo,
            ProviderKind::Neuralwatt => FormKind::Neuralwatt,
            ProviderKind::OpenaiCodex => FormKind::Codex,
            ProviderKind::AnthropicSubscription => FormKind::ClaudeSubscription,
            ProviderKind::Cursor => FormKind::Cursor,
            _ => return None,
        };
        // A Claude API profile pointed at another endpoint is a Custom one that speaks Anthropic.
        let custom_anthropic =
            kind == FormKind::ClaudeApi && !is_claude_default_url(&view.base_url);
        let kind = if custom_anthropic {
            FormKind::Custom
        } else {
            kind
        };
        let mut form = Self {
            original: Some(view.name.clone()),
            excluded: view.excluded_models.clone(),
            ..Self::new(
                kind,
                NewProviderDefaults {
                    name: view.name.clone(),
                    base_url: view.base_url.clone(),
                    models: Vec::new(),
                    default_model: view.default_model.clone(),
                    credential_env: None,
                },
            )
        };
        form.models = view.models.iter().map(ModelRow::from_view).collect();
        if custom_anthropic {
            form.api_format = ApiFormat::Anthropic;
        }
        form.show_quota = view.show_quota;
        form.supports_fast = view.supports_fast;
        form.management_credential
            .clone_from(&view.management_credential);
        form.source_quota_fetched = Some(view.quota_supported);
        form.max_concurrent = view
            .max_concurrent_requests
            .map(|limit| limit.to_string())
            .unwrap_or_default();
        form.stop_percent = view
            .stop_at_quota_used_percent
            .map(|percent| percent.to_string())
            .unwrap_or_default();
        form.stop_balance = view
            .stop_below_balance_usd
            .map(|usd| usd.to_string())
            .unwrap_or_default();
        form.saved_stop_balance = view.stop_below_balance_usd;
        match &view.credential {
            CredentialRef::Env { var } => {
                form.env_credential = true;
                form.env_var.clone_from(var);
                form.account.clear();
            }
            CredentialRef::Keyring { service, account } => {
                form.env_credential = false;
                form.keyring_service.clone_from(service);
                form.account.clone_from(account);
            }
        }
        Some(form)
    }

    fn model_inputs(&self) -> Result<Vec<ModelInput>, String> {
        self.models
            .iter()
            .map(|model| {
                let context_override = match parse_context(&model.context) {
                    None => None,
                    Some(Ok(window)) => Some(window),
                    Some(Err(())) => {
                        return Err(format!(
                            "The context window of {} must be a number such as 400000 or 400k.",
                            model.id
                        ));
                    }
                };
                Ok(ModelInput {
                    id: model.id.clone(),
                    enabled: model.enabled,
                    kind: (model.kind != model.original_kind).then_some(model.kind),
                    context_override,
                })
            })
            .collect()
    }

    /// What the wire carries of the switch: only an off switch of a kind with a quota, because
    /// on is what no value means.
    fn quota_input(&self) -> Option<bool> {
        (self.kind.quota_supported() && !self.show_quota).then_some(false)
    }

    /// Whether the form turns Fast on: only a Custom provider that speaks the OpenAI format has
    /// the switch, so no other form ever sends it.
    fn fast_input(&self) -> bool {
        self.kind == FormKind::Custom && self.api_format == ApiFormat::OpenAi && self.supports_fast
    }

    /// The Fast switch of a Custom provider that speaks the OpenAI format: what Routing and the
    /// model picker offer for its models. A route that already uses Fast keeps it either way.
    pub(super) fn draw_fast_offer(&mut self, ui: &mut egui::Ui) {
        if self.kind != FormKind::Custom || self.api_format != ApiFormat::OpenAi {
            return;
        }
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label("Offer Fast speed");
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                switch(ui, &mut self.supports_fast, "Offer Fast speed");
            });
        });
        ui.label(muted(
            "Turn on only if this endpoint accepts `service_tier` (Fast sends `service_tier = \"priority\"`). Routes that already use Fast keep it either way.",
        ));
    }

    /// The cap the field holds: none for an empty field, else a positive whole number. A reason
    /// is returned for anything else, so the save is refused before it is sent.
    fn max_concurrent_input(&self) -> Result<Option<u32>, String> {
        parse_request_limit(&self.max_concurrent)
    }

    /// The input of an API key kind with its credential, models and limits worked out.
    #[allow(clippy::too_many_arguments)]
    fn api_input(
        &self,
        name: String,
        base_url: String,
        credential: CredentialRef,
        models: Vec<ModelInput>,
        excluded_models: Vec<String>,
        default_model: String,
        written: Written,
    ) -> ProviderInput {
        let Written {
            supports_fast,
            show_quota,
            max_concurrent_requests,
            stop_at_quota_used_percent,
            stop_below_balance_usd,
            management_credential,
        } = written;
        match self.kind {
            FormKind::Openai => ProviderInput::Openai {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                max_concurrent_requests,
            },
            FormKind::ClaudeApi => ProviderInput::Anthropic {
                name,
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                max_concurrent_requests,
            },
            FormKind::Custom if self.api_format == ApiFormat::Anthropic => {
                ProviderInput::Anthropic {
                    name,
                    base_url,
                    credential,
                    models,
                    excluded_models,
                    default_model,
                    max_concurrent_requests,
                }
            }
            _ => ProviderInput::OpenaiCompatible {
                name,
                kind: match self.kind {
                    FormKind::Kimi => OpenaiCompatibleKind::KimiSubscription,
                    FormKind::OpencodeGo => OpenaiCompatibleKind::OpencodeGo,
                    FormKind::Neuralwatt => OpenaiCompatibleKind::Neuralwatt,
                    FormKind::Openrouter => OpenaiCompatibleKind::Openrouter,
                    _ => OpenaiCompatibleKind::OpenaiCompatible,
                },
                base_url,
                credential,
                models,
                excluded_models,
                default_model,
                show_quota,
                max_concurrent_requests,
                stop_at_quota_used_percent,
                stop_below_balance_usd,
                management_credential,
                supports_fast,
            },
        }
    }

    /// The input the form stands for, or what is missing. The core validates the rest and
    /// says why it refuses.
    pub(super) fn to_input(&self) -> Result<ProviderInput, String> {
        let name = self.name.trim().to_owned();
        let base_url = self.base_url.trim().to_owned();
        if name.is_empty() {
            return Err("Enter a provider name.".into());
        }
        // A Codex provider has no address to enter (it is not shown); whatever the file holds is
        // sent back as it is.
        if base_url.is_empty() && self.kind != FormKind::Codex {
            return Err("Enter a base URL.".into());
        }
        let models = self.model_inputs()?;
        if !self.new_model.trim().is_empty() {
            return Err(MODEL_PENDING.into());
        }
        let default_model = self.default_model.trim().to_owned();
        if self
            .models
            .iter()
            .any(|model| model.id == default_model && model.kind == ModelKind::ImageGeneration)
        {
            return Err("An image model cannot be the default chat model.".into());
        }
        let show_quota = self.quota_input();
        let max_concurrent_requests = self.max_concurrent_input()?;
        let written = Written {
            supports_fast: self.fast_input(),
            show_quota,
            max_concurrent_requests,
            stop_at_quota_used_percent: self.stop_percent_input()?,
            stop_below_balance_usd: self.stop_balance_input()?,
            management_credential: self.management_input(),
        };
        let excluded_models = if self.kind.has_excluded_models() {
            // A typed ID is kept until it is added: a save would otherwise drop it unseen.
            if !self.new_excluded.trim().is_empty() {
                return Err(EXCLUDE_PENDING.into());
            }
            self.excluded.clone()
        } else {
            Vec::new()
        };
        // A signed-in Codex form shows no account: the core writes its own over what is sent,
        // so the name is sent whatever the hidden field holds.
        let account = if self.kind == FormKind::Codex && self.signed_in.is_some() {
            name.clone()
        } else {
            self.account.trim().to_owned()
        };
        if !self.kind.names_credential() && account.is_empty() {
            return Err("Enter the credential account that holds the sign-in.".into());
        }
        Ok(match self.kind {
            FormKind::Custom
            | FormKind::Openai
            | FormKind::Openrouter
            | FormKind::ClaudeApi
            | FormKind::Kimi
            | FormKind::OpencodeGo
            | FormKind::Neuralwatt => {
                let credential = if self.env_credential {
                    let var = self.env_var.trim().to_owned();
                    if var.is_empty() {
                        return Err("Enter the environment variable name.".into());
                    }
                    CredentialRef::Env { var }
                } else {
                    let service = self.keyring_service.trim().to_owned();
                    if service.is_empty() {
                        return Err("Enter the service and account.".into());
                    }
                    if account.is_empty() {
                        // No account typed: the core names it when it saves the key.
                        if !self.is_typed_key() {
                            return Err("Enter the service and account.".into());
                        }
                        if self.api_key.is_blank() {
                            return Err(TYPED_KEY_MISSING.into());
                        }
                    }
                    CredentialRef::Keyring { service, account }
                };
                self.api_input(
                    name,
                    base_url,
                    credential,
                    models,
                    excluded_models,
                    default_model,
                    written,
                )
            }
            FormKind::Codex => ProviderInput::Codex {
                name,
                account,
                base_url,
                models,
                default_model,
                show_quota,
                max_concurrent_requests,
                stop_at_quota_used_percent: written.stop_at_quota_used_percent,
                stop_below_balance_usd: written.stop_below_balance_usd,
            },
            FormKind::ClaudeSubscription | FormKind::Cursor => ProviderInput::Subscription {
                name,
                kind: if self.kind == FormKind::Cursor {
                    SubscriptionKind::Cursor
                } else {
                    SubscriptionKind::AnthropicSubscription
                },
                account,
                base_url,
                models,
                excluded_models,
                default_model,
                show_quota,
                max_concurrent_requests,
                stop_at_quota_used_percent: written.stop_at_quota_used_percent,
                stop_below_balance_usd: written.stop_below_balance_usd,
            },
        })
    }
}

/// The Max concurrent requests field: its label, the text, the reason the text was refused (when
/// there is one) and the help. Shared by the provider form and the provider the form cannot write.
pub(super) fn request_limit_field(
    ui: &mut egui::Ui,
    text: &mut String,
    enabled: bool,
    error: Option<&str>,
    disabled_reason: Option<&str>,
) {
    let width = ui.available_width();
    let label = ui
        .horizontal(|ui| {
            let label = ui.label("Max concurrent requests");
            info_mark(ui, "About max concurrent requests", MAX_CONCURRENT_HELP);
            label
        })
        .inner;
    let field = ui
        .add_enabled(
            enabled,
            egui::TextEdit::singleline(text)
                .hint_text("Empty for no limit")
                .desired_width(width)
                .background_color(palette().INPUT),
        )
        .labelled_by(label.id)
        .on_hover_text(MAX_CONCURRENT_HELP);
    // The caller knows why the field is off; it is not guessed from being disabled.
    if let Some(reason) = disabled_reason {
        field.on_disabled_hover_text(reason);
    }
    if let Some(error) = error {
        crate::theme::widgets::reason_label(ui, palette().ERROR_FG, error);
    }
}

/// The cap a Max concurrent requests text stands for: none for an empty text, else a whole
/// number from 1 to `u32::MAX`. Anything else gets the reason it is refused for.
pub(super) fn parse_request_limit(text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse::<u32>().ok())
        .flatten()
        .filter(|limit| *limit > 0)
        .map(Some)
        .ok_or_else(|| MAX_CONCURRENT_REASON.to_owned())
}

/// A switch painted as a pill with a knob; its accessible name is `label` and it reads as
/// checked while on.
pub(super) fn switch(ui: &mut egui::Ui, on: &mut bool, label: &str) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(vec2(30.0, 16.0), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let enabled = ui.is_enabled();
    let checked = *on;
    response
        .widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, checked, label));
    let t = ui
        .ctx()
        .animate_bool_with_time(response.id, checked, HOVER_FADE);
    let track = palette().BORDER.lerp_to_gamma(palette().ACCENT, t);
    let painter = ui.painter();
    painter.rect_filled(rect, rect.height() / 2.0, track);
    let knob = egui::lerp(rect.left() + 8.0..=rect.right() - 8.0, t);
    painter.circle_filled(egui::pos2(knob, rect.center().y), 6.0, palette().ACCENT_FG);
    response.on_hover_text(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::{Harness, kittest::Queryable};

    const MODEL_PENDING_EXPECTED: &str = MODEL_PENDING;

    fn form(kind: FormKind) -> ProviderForm {
        let mut form = ProviderForm::new(
            kind,
            NewProviderDefaults {
                name: "p".into(),
                base_url: "https://x.test".into(),
                models: vec!["chat-a".into(), "gpt-image-2".into()],
                default_model: "chat-a".into(),
                credential_env: None,
            },
        );
        form.env_credential = true;
        form.env_var = "KEY".into();
        form
    }

    fn model_form_screen(size: egui::Vec2, form: ProviderForm) -> Harness<'static, ProviderForm> {
        let mut screen = Harness::builder()
            .allow_missing_glyphs()
            .with_size(size)
            .build_ui_state(
                |ui, form: &mut ProviderForm| {
                    ui.label(crate::theme::text::section(format!(
                        "MODELS ({})",
                        form.models.len()
                    )));
                    form.draw_models(ui);
                },
                form,
            );
        crate::theme::style::install_preset(
            &screen.ctx,
            crate::theme::style::ThemePreset::Graphite,
        );
        screen.run_steps(3);
        screen
    }

    fn capture_model_form(screen: &mut Harness<'static, ProviderForm>, name: &str) {
        if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
            screen
                .render()
                .unwrap()
                .save(std::path::Path::new(&dir).join(format!("{name}.png")))
                .unwrap();
        }
    }

    // Given: the models a fetch found, one named by the catalog and one not
    // Then: the named one is shown by its name, the other by its ID, and with no list every model
    //       is shown by its ID; a form sends what it excludes as IDs, in order, each once
    #[test]
    fn an_excluded_model_is_named_by_the_list_and_sent_by_id() {
        use workbench_protocol::namespaces::settings::{CapabilityState, ModelCapabilities};
        let unknown = CapabilityState::Unknown;
        let found = ProviderModelCandidates {
            operation_id: workbench_protocol::ids::OperationId::new("fetch").unwrap(),
            provider: "p".into(),
            models: vec!["named".into(), "bare".into()],
            truncated: false,
            details: vec![ModelCapabilities {
                id: "named".into(),
                display_name: Some("Named Model".into()),
                reasoning_efforts: Vec::new(),
                default_reasoning_effort: None,
                fast: unknown,
                ultrafast: unknown,
                daybreak_blue: unknown,
                daybreak_red: unknown,
            }],
            account: None,
        };
        let fetched = ExcludeChoices::Fetched(&found);
        assert_eq!(fetched.name_of("named"), "Named Model");
        assert_eq!(fetched.name_of("bare"), "bare");
        let none = ExcludeChoices::NotFetched { can_fetch: true };
        assert_eq!(none.name_of("named"), "named");

        let mut form = form(FormKind::Cursor);
        assert!(form.exclude("named"));
        assert!(form.exclude("bare"));
        assert!(!form.exclude("named"), "an ID is excluded once");
        assert!(!form.exclude(""));
        let ProviderInput::Subscription {
            excluded_models, ..
        } = form.to_input().unwrap()
        else {
            panic!("expected a subscription provider");
        };
        assert_eq!(excluded_models, ["named", "bare"]);

        form.new_excluded = " typed ".into();
        assert_eq!(form.to_input().unwrap_err(), EXCLUDE_PENDING);
        form.new_excluded = "  ".into();
        assert!(form.to_input().is_ok(), "a blank field holds nothing");
    }

    // Given: a provider form with an ID still typed in its Add model field
    // When: it is saved without adding that ID
    // Then: the save is refused and the text stays in the form instead of being dropped
    #[test]
    fn a_typed_model_id_must_be_added_before_saving() {
        let mut form = form(FormKind::Custom);
        form.new_model = "not-yet-added".into();
        assert_eq!(
            form.to_input().unwrap_err(),
            MODEL_PENDING_EXPECTED,
            "the unsaved text must not silently disappear"
        );
        assert_eq!(form.new_model, "not-yet-added");
        form.new_model = "  ".into();
        assert!(form.to_input().is_ok(), "a blank field holds nothing");
    }

    // Given: a long model ID that makes the model grid wider than a narrow Providers pane
    // When: its add row is shown at 800 logical pixels
    // Then: the inline save warning and the Add model button remain visible, and the button works
    #[test]
    fn the_model_add_row_stays_actionable_at_800_pixels() {
        let mut narrow_form = form(FormKind::Custom);
        narrow_form.models = vec![ModelRow::new(format!("long-model-{}", "x".repeat(160)))];
        narrow_form.new_model = "typed-model".into();
        narrow_form.error = Some(narrow_form.to_input().unwrap_err());
        let mut narrow = model_form_screen(egui::vec2(800.0, 1400.0), narrow_form);
        capture_model_form(&mut narrow, "provider-models-narrow");
        assert_eq!(narrow.state().new_model, "typed-model");
        let window = narrow.ctx.content_rect();
        let add = narrow.get_by_label("Add model");
        assert!(
            window.contains_rect(add.rect()),
            "the Add model button must be within the 800-pixel view: {:?} outside {window:?}",
            add.rect()
        );
        narrow.get_by_label(MODEL_PENDING_EXPECTED);
        add.click();
        narrow.run_steps(2);
        assert!(
            narrow
                .state()
                .models
                .iter()
                .any(|model| model.id == "typed-model"),
            "a pointer click on the visible + adds the typed model"
        );

        let mut warning_form = form(FormKind::Custom);
        warning_form.new_model = "typed-model".into();
        warning_form.error = Some(warning_form.to_input().unwrap_err());
        let mut warning = model_form_screen(egui::vec2(960.0, 900.0), warning_form);
        capture_model_form(&mut warning, "provider-model-pending-id");
        warning.get_by_label(MODEL_PENDING_EXPECTED);
    }

    #[test]
    fn an_image_model_cannot_be_the_default_chat_model() {
        let mut form = form(FormKind::Custom);
        assert!(form.to_input().is_ok());
        form.default_model = "gpt-image-2".into();
        assert_eq!(
            form.to_input().unwrap_err(),
            "An image model cannot be the default chat model."
        );
        // A model the user turned into an image model is refused the same way.
        form.default_model = "chat-a".into();
        form.models[0].kind = ModelKind::ImageGeneration;
        assert!(form.to_input().is_err());
    }

    #[test]
    fn only_a_changed_kind_and_a_typed_context_are_sent() {
        let mut form = form(FormKind::Custom);
        form.models[0].context = "400k".into();
        form.models[1].kind = ModelKind::Chat;
        let ProviderInput::OpenaiCompatible { models, .. } = form.to_input().unwrap() else {
            panic!("expected an OpenAI-compatible provider");
        };
        assert_eq!(models[0].kind, None);
        assert_eq!(models[0].context_override, Some(400_000));
        assert_eq!(
            models[1].kind,
            Some(ModelKind::Chat),
            "a changed kind is sent"
        );
        form.models[0].context = "0".into();
        assert!(form.to_input().unwrap_err().contains("must be a number"));
        form.models[0].context = "250000".into();
        assert!(form.to_input().is_ok());
        assert_eq!(context_text(Some(400_000)), "400k");
        assert_eq!(context_text(Some(250_500)), "250500");
    }

    #[test]
    fn a_credential_is_named_by_variable_or_keyring_entry_and_never_typed_into_the_form() {
        let mut form = form(FormKind::Custom);
        form.env_var = "  OPENAI_KEY ".into();
        let ProviderInput::OpenaiCompatible { credential, .. } = form.to_input().unwrap() else {
            panic!("expected an OpenAI-compatible provider");
        };
        assert_eq!(
            credential,
            CredentialRef::Env {
                var: "OPENAI_KEY".into()
            }
        );
        form.env_var = "  ".into();
        assert_eq!(
            form.to_input().unwrap_err(),
            "Enter the environment variable name."
        );

        form.env_credential = false;
        form.keyring_service = "evorch".into();
        form.account = " ".into();
        assert_eq!(
            form.to_input().unwrap_err(),
            "Enter the service and account."
        );
        form.account = " p ".into();
        let ProviderInput::OpenaiCompatible { credential, .. } = form.to_input().unwrap() else {
            panic!("expected an OpenAI-compatible provider");
        };
        assert_eq!(
            credential,
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "p".into()
            }
        );
    }

    #[test]
    fn an_edited_provider_gives_back_the_credential_it_was_opened_with() {
        for credential in [
            CredentialRef::Env {
                var: "KEY_VAR".into(),
            },
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "work".into(),
            },
        ] {
            let view = ProviderView {
                name: "work".into(),
                kind: ProviderKind::OpenaiCompatible,
                base_url: "https://x.test".into(),
                credential: credential.clone(),
                models: Vec::new(),
                excluded_models: Vec::new(),
                default_model: "chat-a".into(),
                show_quota: true,
                quota_supported: false,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                supports_fast: false,
            };
            let form = ProviderForm::from_view(&view).expect("an editable provider");
            let ProviderInput::OpenaiCompatible {
                credential: sent, ..
            } = form.to_input().unwrap()
            else {
                panic!("expected an OpenAI-compatible provider");
            };
            assert_eq!(sent, credential);
        }
    }

    #[test]
    fn a_login_provider_needs_its_account_and_each_new_one_starts_on_its_own_name() {
        let named = |name: &str| {
            ProviderForm::new(
                FormKind::Codex,
                NewProviderDefaults {
                    name: name.into(),
                    base_url: "https://x.test".into(),
                    models: vec!["chat-a".into()],
                    default_model: "chat-a".into(),
                    credential_env: None,
                },
            )
        };
        let account_of = |form: &ProviderForm| match form.to_input().unwrap() {
            ProviderInput::Codex { account, .. } => account,
            other => panic!("expected a Codex provider: {other:?}"),
        };
        assert_eq!(account_of(&named("codex")), "codex");
        assert_eq!(account_of(&named("codex-2")), "codex-2");
        let mut blank = named("codex");
        blank.account = "  ".into();
        assert_eq!(
            blank.to_input().unwrap_err(),
            "Enter the credential account that holds the sign-in."
        );
    }

    #[test]
    fn the_quota_switch_is_sent_only_when_off_and_only_for_a_kind_with_a_quota() {
        for (kind, supported) in [
            (FormKind::Codex, true),
            (FormKind::ClaudeSubscription, true),
            (FormKind::Cursor, true),
            (FormKind::Kimi, true),
            (FormKind::OpencodeGo, true),
            (FormKind::Neuralwatt, true),
            (FormKind::Custom, false),
            (FormKind::ClaudeApi, false),
        ] {
            let mut form = form(kind);
            assert_eq!(form.kind.quota_supported(), supported);
            assert_eq!(
                form.quota_input(),
                None,
                "on is the default: nothing is written"
            );
            form.show_quota = false;
            assert_eq!(form.quota_input(), supported.then_some(false), "{kind:?}");
        }
    }

    // Given: an API-key gateway added from the form / When: it is saved and read back for editing
    // Then: its kind, credential reference, models and quota switch survive under any profile name
    #[test]
    fn a_hosted_gateway_keeps_its_kind_credential_and_quota_switch_across_edit() {
        for (kind, wire) in [
            (FormKind::OpencodeGo, OpenaiCompatibleKind::OpencodeGo),
            (FormKind::Neuralwatt, OpenaiCompatibleKind::Neuralwatt),
        ] {
            let mut added = form(kind);
            added.name = "my-own-name".into();
            added.show_quota = false;
            let ProviderInput::OpenaiCompatible {
                kind: sent,
                credential,
                default_model,
                show_quota,
                name,
                ..
            } = added.to_input().unwrap()
            else {
                panic!("a gateway is saved as an API-key provider");
            };
            assert_eq!(sent, wire);
            assert_eq!(name, "my-own-name");
            assert_eq!(show_quota, Some(false));

            let provider_kind = match kind {
                FormKind::OpencodeGo => ProviderKind::OpencodeGo,
                _ => ProviderKind::Neuralwatt,
            };
            let reopened = ProviderForm::from_view(&ProviderView {
                name,
                kind: provider_kind,
                base_url: "https://x.test".into(),
                credential: credential.clone(),
                models: Vec::new(),
                excluded_models: Vec::new(),
                default_model,
                show_quota: false,
                quota_supported: true,
                max_concurrent_requests: None,
                stop_at_quota_used_percent: None,
                stop_below_balance_usd: None,
                management_credential: None,
                supports_fast: false,
            })
            .expect("a gateway is editable in the form");
            assert_eq!(reopened.kind, kind);
            assert!(!reopened.show_quota);
            assert!(reopened.env_credential);
            assert_eq!(reopened.env_var, "KEY");
            assert_eq!(
                reopened.to_input().map(|input| matches!(
                    input,
                    ProviderInput::OpenaiCompatible { kind, .. } if kind == wire
                )),
                Ok(true)
            );
        }
    }

    // Given: a Claude API profile under any name, in each credential spelling
    // When: it is opened in the form and read back, renamed, and a subscription is opened beside it
    // Then: it stays an Anthropic API-key input with its own reference (a rename keeps the keychain
    //       account), no quota switch is sent, and the subscription keeps its own input
    #[test]
    fn a_claude_api_profile_is_an_anthropic_input_under_any_name_and_keeps_its_reference() {
        let view = |name: &str, kind, credential| ProviderView {
            name: name.into(),
            kind,
            base_url: "https://api.anthropic.com/v1".into(),
            credential,
            models: Vec::new(),
            excluded_models: vec!["claude-haiku-4-5".into()],
            default_model: "claude-sonnet-4-6".into(),
            show_quota: false,
            quota_supported: false,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        };
        for credential in [
            CredentialRef::Env {
                var: "WORK_ANTHROPIC_KEY".into(),
            },
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "work-account".into(),
            },
        ] {
            let mut form = ProviderForm::from_view(&view(
                "team-claude",
                ProviderKind::Anthropic,
                credential.clone(),
            ))
            .expect("a Claude API profile is editable");
            assert_eq!(form.kind, FormKind::ClaudeApi);
            assert!(form.kind.login().is_none() && !form.kind.quota_supported());
            form.name = "renamed".into();
            let ProviderInput::Anthropic {
                name,
                credential: sent,
                excluded_models,
                ..
            } = form.to_input().unwrap()
            else {
                panic!("expected an Anthropic API-key provider");
            };
            assert_eq!(name, "renamed");
            assert_eq!(sent, credential, "a rename keeps the reference");
            assert_eq!(excluded_models, ["claude-haiku-4-5"]);
        }
        let subscription = ProviderForm::from_view(&view(
            "claude",
            ProviderKind::AnthropicSubscription,
            CredentialRef::Keyring {
                service: "evorch".into(),
                account: "claude".into(),
            },
        ))
        .unwrap();
        assert_eq!(subscription.kind, FormKind::ClaudeSubscription);
        assert!(matches!(
            subscription.to_input().unwrap(),
            ProviderInput::Subscription { .. }
        ));
    }

    #[test]
    fn a_new_claude_api_provider_names_a_reference_and_refuses_an_empty_one() {
        let mut form = form(FormKind::ClaudeApi);
        form.env_var = "ANTHROPIC_API_KEY".into();
        let Ok(ProviderInput::Anthropic { credential, .. }) = form.to_input() else {
            panic!("expected an Anthropic API-key provider");
        };
        assert_eq!(
            credential,
            CredentialRef::Env {
                var: "ANTHROPIC_API_KEY".into()
            }
        );
        form.env_var = " ".into();
        assert_eq!(
            form.to_input().unwrap_err(),
            "Enter the environment variable name."
        );
    }

    fn cap_of(input: ProviderInput) -> Option<u32> {
        input.max_concurrent_requests()
    }

    #[test]
    fn every_kind_sends_the_request_cap_as_typed_and_none_when_empty() {
        for kind in [
            FormKind::Custom,
            FormKind::ClaudeApi,
            FormKind::Kimi,
            FormKind::OpencodeGo,
            FormKind::Neuralwatt,
            FormKind::Codex,
            FormKind::ClaudeSubscription,
            FormKind::Cursor,
        ] {
            let mut form = form(kind);
            assert_eq!(
                cap_of(form.to_input().unwrap()),
                None,
                "{kind:?}: empty is no cap"
            );
            for (typed, cap) in [("1", 1), (" 8 ", 8), ("0042", 42), ("4294967295", u32::MAX)] {
                form.max_concurrent = typed.into();
                assert_eq!(
                    cap_of(form.to_input().unwrap()),
                    Some(cap),
                    "{kind:?} {typed:?}"
                );
            }
            form.max_concurrent = "   ".into();
            assert_eq!(
                cap_of(form.to_input().unwrap()),
                None,
                "{kind:?}: blank is no cap"
            );
        }
    }

    #[test]
    fn a_request_cap_that_is_not_a_positive_whole_number_is_refused_with_a_reason() {
        let mut form = form(FormKind::Custom);
        for typed in [
            "0",
            "00",
            "-1",
            "+3",
            "abc",
            "2.5",
            "1e3",
            "4 5",
            "4294967296",
            "\u{ff11}",
        ] {
            form.max_concurrent = typed.into();
            let reason = form.to_input().unwrap_err();
            assert!(
                reason.contains("whole number from 1 to 4294967295"),
                "{typed:?}: {reason}"
            );
            assert!(reason.contains("leave it empty for no limit"), "{reason}");
        }
    }

    #[test]
    fn the_request_cap_of_a_provider_opens_in_the_form_and_counts_as_an_edit() {
        let view = ProviderView {
            name: "p".into(),
            kind: ProviderKind::Anthropic,
            base_url: "https://x.test".into(),
            credential: CredentialRef::Env { var: "KEY".into() },
            models: Vec::new(),
            excluded_models: Vec::new(),
            default_model: "m".into(),
            show_quota: false,
            quota_supported: false,
            max_concurrent_requests: Some(6),
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: false,
        };
        let opened = ProviderForm::from_view(&view).unwrap();
        assert_eq!(opened.max_concurrent, "6");
        assert_eq!(cap_of(opened.to_input().unwrap()), Some(6));
        let mut form = opened.clone();
        assert!(!form.edited_from(&opened));
        form.max_concurrent.clear();
        assert!(form.edited_from(&opened), "emptying the field is an edit");
        assert_eq!(cap_of(form.to_input().unwrap()), None);
        let without = ProviderForm::from_view(&ProviderView {
            max_concurrent_requests: None,
            ..view
        })
        .unwrap();
        assert_eq!(without.max_concurrent, "");
    }

    // Given: a Custom provider that has Fast on, and the other kinds of form
    // When: it is opened, turned off, and each form is saved with the switch set
    // Then: the switch round-trips and counts as an edit; only a Custom provider that speaks the
    //       OpenAI format sends it
    #[test]
    fn custom_fast_switch_round_trips_and_only_custom_sends_it() {
        let view = ProviderView {
            name: "p".into(),
            kind: ProviderKind::OpenaiCompatible,
            base_url: "https://x.test".into(),
            credential: CredentialRef::Env { var: "KEY".into() },
            models: Vec::new(),
            excluded_models: Vec::new(),
            default_model: "m".into(),
            show_quota: false,
            quota_supported: false,
            max_concurrent_requests: None,
            stop_at_quota_used_percent: None,
            stop_below_balance_usd: None,
            management_credential: None,
            supports_fast: true,
        };
        let opened = ProviderForm::from_view(&view).unwrap();
        assert!(opened.supports_fast);
        assert_eq!(opened.to_input().unwrap().supports_fast(), Some(true));
        let mut turned_off = opened.clone();
        assert!(!turned_off.edited_from(&opened));
        turned_off.supports_fast = false;
        assert!(turned_off.edited_from(&opened), "turning it off is an edit");
        assert_eq!(turned_off.to_input().unwrap().supports_fast(), Some(false));

        let mut anthropic = opened.clone();
        anthropic.api_format = ApiFormat::Anthropic;
        assert_eq!(anthropic.to_input().unwrap().supports_fast(), None);

        for kind in [
            FormKind::Kimi,
            FormKind::Openrouter,
            FormKind::OpencodeGo,
            FormKind::Neuralwatt,
        ] {
            let mut other = form(kind);
            other.supports_fast = true;
            assert_eq!(
                other.to_input().unwrap().supports_fast(),
                Some(false),
                "{kind:?}"
            );
        }
        let mut openai = form(FormKind::Openai);
        openai.supports_fast = true;
        assert_eq!(openai.to_input().unwrap().supports_fast(), None);
    }
}
