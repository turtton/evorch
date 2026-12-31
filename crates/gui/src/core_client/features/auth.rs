//! The controller of the `auth` area inside the settings feature: the credential of every
//! provider, API keys typed in, and browser logins. It has no tab of its own; the Providers
//! section of Model Settings draws it as the Account card of the selected provider.
//!
//! Its tags start at [`TAG_BASE`], so that a reply that reaches the settings feature is told
//! from the replies of the settings' own requests.
//!
//! A login's redirect lands on the machine that runs the core. When this
//! screen runs on another machine, the person pastes the address the browser
//! ended on (or the code) into the box below the login link; the core checks it
//! against that login and uses it once. What is typed or pasted is a secret:
//! it is sent once, cleared from its box at that moment, and never put in a
//! message or a label.
//!
//! As in the other areas an event only says something changed; the status, the
//! login or the operation is then asked for again, and so is every operation
//! whose end was not seen. A command is never sent again by this feature.
use std::collections::{BTreeMap, BTreeSet};

pub(super) mod cloud_token;

use super::{FeatureContext, FeatureReply};
use crate::format::token_expiry;
use crate::panes::provider_widgets::{API_KEY_EMPTY_HINT, API_KEY_STORED_HINT, manage_usage_link};
use crate::panes::web_link::{is_web_url, open_web_url};
use crate::theme::{
    icons,
    text::{medium, muted},
    tokens::*,
    widgets::{accessible, soft_frame, spinner, status_dot},
};
use workbench_protocol::{
    commands::{Command, CommandResult},
    errors::ErrorCode,
    events::UiEvent,
    ids::OperationId,
    namespaces::auth::{
        AuthCommand, AuthEvent, AuthOperationKind, AuthOperationView, AuthQuery, AuthReply,
        AuthResult, AuthStatus, CancelLogin, CredentialFingerprint, CredentialSlot,
        CredentialState, DeleteCredential, LoginInputOutcome, LoginInputRejection, LoginMethod,
        LoginPhase, LoginView, RefreshCredentials, SaveApiKey, SdkProblem, SdkSlotSource,
        SdkSlotView, SecretValue, StartLogin, SubmitLoginInput,
    },
    namespaces::settings::{CredentialRef, ProviderInput},
    operation::{CancelReason, OperationState, OperationView},
    queries::{Query, QueryReply},
    wire::Revision,
};

#[derive(Debug, Clone)]
enum Pending {
    /// `after_refresh`: asked after a refresh that made the core read the settings again, so the
    /// answer is what the next account action may rely on, if no newer refresh began since
    /// (`generation` is the one it was asked in).
    Status {
        after_refresh: bool,
        generation: u64,
    },
    Operation(OperationId),
    Login(OperationId),
    Command(Sent),
    /// A request of the cloud token card (see `cloud_token.rs`).
    Cloud(cloud_token::Pending),
}

#[derive(Debug, Clone)]
enum Sent {
    Operation(OperationId),
    Login(OperationId),
    /// A sign-in of a form was dropped: nothing waits for the answer.
    Discard,
}

/// The login this screen started and what the core says of it.
struct Session {
    id: OperationId,
    /// The provider the login is for.
    profile: String,
    /// The form it is for, when the provider is not saved yet (by the form's serial, not its
    /// name: renaming the form does not detach it).
    draft: Option<u64>,
    view: Option<LoginView>,
}

/// The sign-in an Add form made before its provider is saved. The core keeps it (and the login's
/// id names it) until the save, a discard or a time limit.
struct DraftSignIn {
    serial: u64,
    id: OperationId,
    /// The models were asked for once the sign-in worked.
    fetched: bool,
}

/// What the sign-in of an open form is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DraftState {
    None,
    /// Being prepared, waiting for the code or checking the account.
    Signing,
    /// The core keeps a sign-in that proved an account.
    Signed,
}

/// Where a sign-in panel is drawn: under a saved provider, or in the Add form.
#[derive(Clone, Copy)]
enum LoginTarget<'a> {
    Profile(&'a str),
    Draft(u64),
}

/// The first tag of the auth controller; the settings' own tags stay below it.
pub(super) const TAG_BASE: u64 = 1 << 32;

const SIGN_IN_HOVER: &str = "Saves the provider, then signs in";

/// What [`AuthFeature::credential_of`] can say of a profile's credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CredentialNow {
    /// Not known yet, or a newer status is on its way.
    Unsettled,
    /// The core's fingerprint of the stored credential; none when nothing is stored.
    Settled(Option<CredentialFingerprint>),
}

pub struct AuthFeature {
    next_tag: u64,
    pending: BTreeMap<u64, Pending>,
    status: Option<AuthStatus>,
    operations: BTreeMap<OperationId, AuthOperationView>,
    to_check: BTreeSet<OperationId>,
    /// Operations the core no longer knows (it restarted, or forgot them)
    /// while their end was not seen: what became of them is not known, and
    /// they no longer keep the screen busy.
    lost: BTreeSet<OperationId>,
    session: Option<Session>,
    /// What is being typed into the box of the login link.
    paste: String,
    /// The API key being typed, by profile.
    keys: BTreeMap<String, String>,
    message: String,
    status_stale: bool,
    status_in_flight: bool,
    login_stale: bool,
    login_in_flight: bool,
    /// The sign-in of the open Add form, when it made one.
    draft: Option<DraftSignIn>,
    /// Sign-ins dropped on purpose: their end says nothing.
    quiet: BTreeSet<OperationId>,
    confirm_delete: Option<String>,
    /// Whether the status is known to follow the saved settings: the core read them again
    /// (`RefreshCredentials`) after the last change and the status was read after that. A
    /// credential action waits for it, so what it asks about and what the core deletes agree.
    trusted: bool,
    /// The refresh that is to make the status trusted.
    trusting: Option<OperationId>,
    awaiting_status: bool,
    /// Counts the refreshes that began: a status asked in an older one is no proof.
    generation: u64,
    now: fn() -> u64,
    /// The Fly.io token card, with its own table of operations.
    pub(super) cloud: cloud_token::CloudToken,
}

impl Default for AuthFeature {
    fn default() -> Self {
        Self {
            next_tag: TAG_BASE,
            pending: BTreeMap::new(),
            status: None,
            operations: BTreeMap::new(),
            to_check: BTreeSet::new(),
            lost: BTreeSet::new(),
            session: None,
            paste: String::new(),
            keys: BTreeMap::new(),
            message: String::new(),
            status_stale: true,
            status_in_flight: false,
            login_stale: false,
            login_in_flight: false,
            draft: None,
            quiet: BTreeSet::new(),
            confirm_delete: None,
            trusted: false,
            trusting: None,
            awaiting_status: false,
            generation: 0,
            now: unix_now,
            cloud: cloud_token::CloudToken::default(),
        }
    }
}

#[cfg(test)]
impl AuthFeature {
    /// The sentence the provider credentials show.
    pub(super) fn message(&self) -> &str {
        &self.message
    }

    pub(super) fn with_clock(now: fn() -> u64) -> Self {
        Self {
            now,
            ..Self::default()
        }
    }
}

fn new_operation() -> OperationId {
    OperationId::new(format!("gui-auth-{}", uuid::Uuid::new_v4())).expect("a uuid fits")
}

fn method_label(method: LoginMethod) -> &'static str {
    match method {
        LoginMethod::Codex => "Codex",
        LoginMethod::Claude => "Claude",
        LoginMethod::Cursor => "Cursor",
        LoginMethod::ClaudeAgentSdk => "Claude",
    }
}

fn unix_now() -> u64 {
    web_time::SystemTime::now()
        .duration_since(web_time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The sign-in button of a Codex provider, whatever its state (Sign in with ChatGPT guidelines).
const CONTINUE_WITH_CHATGPT: &str = "Continue with ChatGPT";

/// What a Codex sign-in asks of the person in the browser.
const CODEX_BROWSER_STEPS: &str =
    "In the browser, sign in, choose the workspace, and allow evorch to use your ChatGPT plan.";

/// A Codex sign-in takes only the final callback URL; it has no code to paste.
const CODEX_PASTE_HINT: &str = "Paste the final callback URL.";

/// What an Agent SDK sign-in asks of the person in the browser.
const SDK_BROWSER_STEPS: &str = "Sign in in the browser, then paste the code shown on the page.";

const SDK_PASTE_HINT: &str = "Paste the code shown after sign-in";

/// The core has the code and is asking the service whose account it is.
const CHECKING_ACCOUNT: &str = "Checking the account…";

/// The sign-in of an Add form that the core keeps until Save.
const SIGNED_IN_NOT_SAVED: &str = "Signed in \u{b7} not saved yet";
const KEPT_UNTIL_SAVE: &str = "Kept until you save. Discard drops this sign-in.";
const SIGN_IN_BEFORE_SAVE: &str = "Sign in before you save, to list the models this account can use. Nothing is saved until you press Save.";
const NAME_AND_ADDRESS_FIRST: &str = "Enter a name and a base URL first";
/// The same two for a Codex form, which has no base URL and can be saved without a sign-in.
const ADDED_ON_SAVE: &str = "The provider is added when you press Save.";
const NAME_FIRST: &str = "Enter a name first";

fn rejection_label(reason: LoginInputRejection, method: Option<LoginMethod>) -> &'static str {
    match reason {
        LoginInputRejection::Malformed if method == Some(LoginMethod::Codex) => {
            "Paste the final callback URL. It starts with http://127.0.0.1."
        }
        LoginInputRejection::Malformed if method == Some(LoginMethod::ClaudeAgentSdk) => {
            "Paste the code shown on the page after sign-in."
        }
        LoginInputRejection::UnknownLogin => "This sign-in was not found.",
        LoginInputRejection::NotWaiting => "This sign-in is not waiting for input.",
        LoginInputRejection::AlreadyUsed => "This sign-in already used its input.",
        LoginInputRejection::Expired => "The sign-in expired. Start again.",
        LoginInputRejection::StateMismatch => {
            "This input belongs to another sign-in. Start again from the link shown."
        }
        LoginInputRejection::Malformed => "Paste the authorization code or final callback URL.",
    }
}

fn failure_label(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::Busy => "Sign-in could not complete (the port is busy or unreachable).",
        ErrorCode::InvalidRequest => {
            "This is not possible (authorization was refused or the profile does not support it)."
        }
        ErrorCode::NotFound => "The profile was not found.",
        ErrorCode::StaleRevision => {
            "The account or the providers sharing it changed since the question was shown; nothing was deleted. Check it and try again."
        }
        ErrorCode::StorageUnavailable => "The credential could not be saved or deleted.",
        _ => "The operation failed.",
    }
}

impl AuthFeature {
    fn tag(&mut self, pending: Pending) -> u64 {
        self.next_tag += 1;
        self.pending.insert(self.next_tag, pending);
        self.next_tag
    }

    fn running(&self) -> bool {
        self.operations.iter().any(|(id, view)| {
            !view.operation.state.is_final()
                && view.kind != AuthOperationKind::Login
                && !self.lost.contains(id)
        })
    }

    /// The core answers `not_found` for an operation whose end was not seen.
    /// Its result is unknown, not failed: the busy state is cleared, a login
    /// session of it is dropped, and the credential status is read again, which
    /// shows what the operation left behind.
    fn operation_lost(&mut self, id: &OperationId) {
        if !self.operations.contains_key(id) {
            return;
        }
        self.lost.insert(id.clone());
        if self.session.as_ref().is_some_and(|s| &s.id == id) {
            self.session = None;
            self.paste.clear();
        }
        if self.draft.as_ref().is_some_and(|draft| &draft.id == id) {
            self.draft = None;
        }
        self.status_stale = true;
        self.message =
            "The result of the operation could not be confirmed (the core may have restarted). Check the credential status.".into();
    }

    fn login_active(&self) -> bool {
        self.session.is_some()
    }

    fn operation_update(&mut self, view: AuthOperationView) {
        let id = view.operation.operation_id.clone();
        let Some(known) = self.operations.get(&id) else {
            return;
        };
        // An end is final: an older reply arriving after the completion
        // (still `Pending`) does not make the screen busy again.
        if known.operation.state.is_final() && !view.operation.state.is_final() {
            return;
        }
        let state = view.operation.state;
        let kind = view.kind;
        let detail = view.message.clone();
        // The core's sentences for a Codex sign-in or sign-out say what happened in full, so they
        // are shown alone, without the general sentence of their code.
        let codex = self.is_codex(view.profile.as_deref());
        let draft = self.draft.as_ref().is_some_and(|draft| draft.id == id);
        let sdk = draft || self.is_sdk(view.profile.as_deref());
        self.operations.insert(id.clone(), view);
        self.lost.remove(&id);
        if !state.is_final() {
            return;
        }
        let quiet = self.quiet.remove(&id);
        if draft && !matches!(state, OperationState::Ready) {
            self.draft = None;
        }
        self.status_stale = true;
        if kind == AuthOperationKind::RefreshStatus
            && self.trusting.as_ref() == Some(&id)
            && matches!(state, OperationState::Ready)
        {
            self.awaiting_status = true;
        }
        if kind == AuthOperationKind::Login && self.session.as_ref().is_some_and(|s| s.id == id) {
            self.session = None;
            self.paste.clear();
        }
        self.message = match state {
            _ if quiet => String::new(),
            OperationState::Ready => match kind {
                // The card of a form says what the sign-in is (kept, not saved yet).
                AuthOperationKind::Login if draft => String::new(),
                AuthOperationKind::Login => "Signed in.".into(),
                AuthOperationKind::SaveApiKey => "API key saved.".into(),
                AuthOperationKind::DeleteCredential if codex => {
                    detail.unwrap_or_else(|| "Signed out.".into())
                }
                AuthOperationKind::DeleteCredential => "Credential deleted.".into(),
                AuthOperationKind::RefreshStatus
                | AuthOperationKind::StoreDiscordToken
                | AuthOperationKind::RemoveDiscordToken
                | AuthOperationKind::RefreshDiscordCredential
                | AuthOperationKind::StoreCloudToken
                | AuthOperationKind::RemoveCloudToken
                | AuthOperationKind::RefreshCloudCredential => String::new(),
            },
            // The core words what went wrong with an Agent SDK sign-in (the plan, the account,
            // the code); the general sentence of its code is about a port and does not fit.
            OperationState::Failed { .. } if sdk && kind == AuthOperationKind::Login => {
                detail.unwrap_or_else(|| "The sign-in did not finish. Sign in again.".into())
            }
            OperationState::Failed { code } => match detail {
                Some(detail) if codex && kind == AuthOperationKind::Login => detail,
                Some(detail) if code != ErrorCode::StaleRevision => {
                    format!("{} {detail}", failure_label(code))
                }
                _ => failure_label(code).to_owned(),
            },
            OperationState::Cancelled { reason } => match reason {
                CancelReason::Requested => "Sign-in cancelled.".into(),
                CancelReason::Restart | CancelReason::Shutdown => {
                    "Interrupted by a restart or shutdown. Sign in again.".into()
                }
            },
            OperationState::Pending => String::new(),
        };
    }

    fn send(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        id: OperationId,
        kind: AuthOperationKind,
        profile: Option<String>,
        command: AuthCommand,
    ) {
        self.operations.insert(
            id.clone(),
            AuthOperationView {
                operation: OperationView {
                    operation_id: id.clone(),
                    state: OperationState::Pending,
                    revision: Revision(0),
                    result: None,
                },
                kind,
                profile,
                message: None,
            },
        );
        let tag = self.tag(Pending::Command(Sent::Operation(id)));
        ctx.command(tag, Command::Auth(command));
    }

    pub(super) fn slot(&self, profile: &str) -> Option<&CredentialSlot> {
        self.status
            .as_ref()
            .and_then(|status| status.slots.iter().find(|slot| slot.profile == profile))
    }

    /// Whether `profile` is an Agent SDK provider set up in the config file whose slot the core
    /// has read since it read the providers: nothing of a keychain stands in its way.
    pub(super) fn sdk_config_file_settled(&self, profile: &str) -> bool {
        self.trusted
            && !self.status_stale
            && !self.status_in_flight
            && self.slot(profile).is_some_and(|slot| {
                slot.sdk.is_some_and(|sdk| {
                    sdk.source == SdkSlotSource::ConfigFile && sdk.problem.is_none()
                })
            })
    }

    /// Whether `profile` is a managed Agent SDK provider that is not signed in (and can be).
    pub(super) fn needs_sdk_sign_in(&self, profile: &str) -> bool {
        self.slot(profile).is_some_and(|slot| {
            slot.sdk.is_some_and(|sdk| {
                sdk.source == SdkSlotSource::Managed
                    && sdk.problem.is_none()
                    && !matches!(slot.state, CredentialState::Present { .. })
            })
        })
    }

    /// Whether `profile` signs in on the Agent SDK (a managed or hand-set-up Claude provider).
    pub(super) fn is_sdk_profile(&self, profile: &str) -> bool {
        self.is_sdk(Some(profile))
    }

    /// Whether `profile` signs in on the Agent SDK (a managed or hand-set-up Claude provider).
    fn is_sdk(&self, profile: Option<&str>) -> bool {
        profile
            .and_then(|name| self.slot(name))
            .is_some_and(|slot| slot.sdk.is_some())
    }

    /// Whether `profile` signs in with ChatGPT (a Codex provider).
    fn is_codex(&self, profile: Option<&str>) -> bool {
        profile
            .and_then(|name| self.slot(name))
            .is_some_and(|slot| slot.login == Some(LoginMethod::Codex))
    }

    /// Whether an operation of this controller is running (a login waiting for a person is not
    /// one: the buttons stay available around it).
    pub(super) fn busy(&self) -> bool {
        self.running()
    }

    /// Whether a login can be started now: nothing runs and no other login waits.
    pub(super) fn can_start_login(&self) -> bool {
        !self.held() && !self.login_active()
    }

    /// What the sign-in made for the open form `serial` is doing.
    pub(super) fn draft_state(&self, serial: u64) -> DraftState {
        let Some(draft) = self.draft.as_ref().filter(|draft| draft.serial == serial) else {
            return DraftState::None;
        };
        match self.operations.get(&draft.id) {
            _ if self.lost.contains(&draft.id) => DraftState::None,
            Some(view) if matches!(view.operation.state, OperationState::Ready) => {
                DraftState::Signed
            }
            Some(view) if !view.operation.state.is_final() => DraftState::Signing,
            _ => DraftState::None,
        }
    }

    /// The sign-in the core keeps for the open form `serial`, once it proved an account.
    pub(super) fn draft_signed(&self, serial: u64) -> Option<OperationId> {
        (self.draft_state(serial) == DraftState::Signed)
            .then(|| self.draft.as_ref().map(|draft| draft.id.clone()))
            .flatten()
    }

    /// The sign-in of form `serial`, the first time it is seen to have worked: the models it
    /// found are asked for once.
    pub(super) fn take_new_sign_in(&mut self, serial: u64) -> Option<OperationId> {
        let id = self.draft_signed(serial)?;
        let draft = self.draft.as_mut().filter(|draft| !draft.fetched)?;
        draft.fetched = true;
        Some(id)
    }

    /// Start the sign-in of an Add form that is not saved. A sign-in the form already holds is
    /// replaced: the core drops it when the new one is kept, and the form asks for it to go now.
    pub(super) fn start_draft_login(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        serial: u64,
        input: ProviderInput,
    ) {
        if self.login_active() || self.running() || self.draft_state_any() == DraftState::Signing {
            return;
        }
        self.discard_draft(ctx);
        let profile = input.name().to_owned();
        let id = new_operation();
        self.draft = Some(DraftSignIn {
            serial,
            id: id.clone(),
            fetched: false,
        });
        self.send(
            ctx,
            id.clone(),
            AuthOperationKind::Login,
            Some(profile.clone()),
            AuthCommand::StartLogin(StartLogin {
                draft: Some(Box::new(input)),
                operation_id: id,
                profile,
            }),
        );
    }

    fn draft_state_any(&self) -> DraftState {
        self.draft
            .as_ref()
            .map_or(DraftState::None, |draft| self.draft_state(draft.serial))
    }

    /// Keep or drop the sign-in of an open form. `form` is the open Add form that can hold one:
    /// its serial, and whether it is still not saved. A sign-in of a form that is gone (closed,
    /// discarded, another one opened) is dropped; one whose form was saved was taken by the save.
    pub(super) fn reconcile_draft(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        form: Option<(u64, bool)>,
    ) {
        let Some(serial) = self.draft.as_ref().map(|draft| draft.serial) else {
            return;
        };
        match form {
            Some((open, true)) if open == serial => {}
            Some((open, false)) if open == serial => self.draft = None,
            _ => self.discard_draft(ctx),
        }
    }

    /// Drop the sign-in of a form: the core is asked to let go of it (a login being made is
    /// cancelled, one it keeps is dropped), and its end is not told to the person.
    pub(super) fn discard_draft(&mut self, ctx: &mut FeatureContext<'_>) {
        let Some(id) = self.draft.as_ref().map(|draft| draft.id.clone()) else {
            return;
        };
        let Some(view) = self.operations.get(&id) else {
            self.draft = None;
            return;
        };
        let ended = view.operation.state.is_final();
        let kept = matches!(view.operation.state, OperationState::Ready);
        let known = self
            .session
            .as_ref()
            .is_some_and(|session| session.id == id);
        if !ended && !known {
            // The core has not answered the start yet: there is no login to name; try again.
            return;
        }
        self.draft = None;
        if self.lost.contains(&id) || (ended && !kept) {
            return;
        }
        if !ended {
            self.quiet.insert(id.clone());
        }
        let tag = self.tag(Pending::Command(Sent::Discard));
        ctx.command(
            tag,
            Command::Auth(AuthCommand::CancelLogin(CancelLogin { login_id: id })),
        );
    }

    /// Whether credential actions wait: an operation runs, or the status is not yet known to
    /// follow the saved settings.
    fn held(&self) -> bool {
        self.running() || !self.trusted
    }

    /// The saved providers changed (or the section was opened): the core reads them again
    /// before a credential action is offered.
    pub(super) fn distrust(&mut self) {
        self.trusted = false;
        self.trusting = None;
        self.awaiting_status = false;
        self.generation += 1;
        self.status_stale = true;
    }

    /// Whether a sign-in of `profile` is being prepared or waits for a person.
    pub(super) fn login_of(&self, profile: &str) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.draft.is_none() && s.profile == profile)
            || self.operations.iter().any(|(id, view)| {
                view.kind == AuthOperationKind::Login
                    && !view.operation.state.is_final()
                    && !self.lost.contains(id)
                    && view.profile.as_deref() == Some(profile)
                    && self.draft.as_ref().is_none_or(|draft| &draft.id != id)
            })
    }

    /// The other providers that use the keychain account `slot` names. The credential store
    /// keys on the account alone, so the service is no part of it.
    fn shared_with(&self, name: &str, slot: &CredentialSlot) -> Vec<String> {
        let CredentialRef::Keyring { account, .. } = &slot.storage else {
            return Vec::new();
        };
        self.status.as_ref().map_or_else(Vec::new, |status| {
            status
                .slots
                .iter()
                .filter(|other| {
                    other.profile != name
                        && matches!(&other.storage, CredentialRef::Keyring { account: a, .. } if a == account)
                })
                .map(|other| other.profile.clone())
                .collect()
        })
    }

    /// The dot color, the sentence and whether it is fine, for the credential of `name`.
    pub(super) fn state_of(&self, name: &str) -> (egui::Color32, String, bool) {
        let slot = self.slot(name);
        let summary = summary(
            slot,
            self.status.is_some(),
            slot.and_then(|slot| slot.login),
            true,
            (self.now)(),
        );
        (summary.tone.color(), summary.text, summary.tone == Tone::Ok)
    }

    /// Which credential the core holds for `profile` now, or `Unsettled` while that is not
    /// known: the status has not been read since the core read the saved providers again (the
    /// screen distrusts it on opening, on a save and on a reconnect), a newer status was
    /// announced or is being read, the core has not read the slot yet, or the slot is read
    /// from another place than `storage` (the saved reference changed and the status does not
    /// follow it yet). It is the same value whichever client changed the credential and however
    /// many notices told of it, so a caller compares it with the one it asked with and counts
    /// nothing.
    pub(super) fn credential_of(&self, profile: &str, storage: &CredentialRef) -> CredentialNow {
        if !self.trusted || self.status_stale || self.status_in_flight {
            return CredentialNow::Unsettled;
        }
        match self.slot(profile) {
            Some(slot) if slot.state == CredentialState::Unknown || slot.storage != *storage => {
                CredentialNow::Unsettled
            }
            Some(slot) => CredentialNow::Settled(slot.fingerprint),
            // Past the slots a status lists: no credential the core tells apart.
            None => CredentialNow::Settled(None),
        }
    }

    /// Whether a status that is relied on reads `profile` from another place than `storage`.
    pub(super) fn storage_moved(&self, profile: &str, storage: &CredentialRef) -> bool {
        self.trusted
            && self
                .slot(profile)
                .is_some_and(|slot| slot.storage != *storage)
    }

    /// Forget a question about deleting a credential.
    pub(super) fn cancel_confirm(&mut self) {
        self.confirm_delete = None;
    }

    /// Forget the sentence about the last operation.
    pub(super) fn clear_message(&mut self) {
        self.message.clear();
    }

    /// Say something about the last operation under the Account card.
    pub(super) fn say(&mut self, text: &str) {
        self.message = text.to_owned();
    }

    /// Drop what was being typed for `profile` (it was deleted or renamed).
    pub(super) fn forget(&mut self, profile: &str) {
        self.keys.remove(profile);
        if self.confirm_delete.as_deref() == Some(profile) {
            self.confirm_delete = None;
        }
    }

    /// Re-read the credential store of every provider (the Refresh icon).
    pub(super) fn refresh(&mut self, ctx: &mut FeatureContext<'_>) {
        if self.running() {
            return;
        }
        let id = new_operation();
        // Whatever started it (opening, a save, the icon): the status is not relied on until the
        // core has read again and the status after that has arrived.
        self.distrust();
        self.trusting = Some(id.clone());
        self.send(
            ctx,
            id.clone(),
            AuthOperationKind::RefreshStatus,
            None,
            AuthCommand::RefreshCredentials(RefreshCredentials { operation_id: id }),
        );
    }

    /// Start the browser login of `profile`.
    pub(super) fn start_login(&mut self, ctx: &mut FeatureContext<'_>, profile: &str) {
        if self.login_active() || self.running() {
            return;
        }
        let id = new_operation();
        self.send(
            ctx,
            id.clone(),
            AuthOperationKind::Login,
            Some(profile.to_owned()),
            AuthCommand::StartLogin(StartLogin {
                draft: None,
                operation_id: id,
                profile: profile.to_owned(),
            }),
        );
    }

    /// The Account card of one provider: what its credential is, and everything that can be
    /// done with it. Nothing typed here leaves the screen but in the one command that carries
    /// it, and nothing of it is kept afterwards.
    pub(super) fn account_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        account: &Account<'_>,
    ) -> Option<AccountAction> {
        if let Some(form) = &account.draft {
            return self.draft_card(ui, ctx, form);
        }
        let slot = account.profile.and_then(|name| self.slot(name)).cloned();
        let shared = slot
            .as_ref()
            .zip(account.profile)
            .map(|(slot, name)| self.shared_with(name, slot))
            .unwrap_or_default();
        let login = slot.as_ref().and_then(|slot| slot.login).or(account.login);
        let summary = summary(
            slot.as_ref(),
            self.status.is_some(),
            login,
            account.profile.is_some(),
            (self.now)(),
        );
        let mut outcome = None;
        soft_frame(palette().SURFACE_RAISED)
            .stroke(egui::Stroke::new(1.0, palette().BORDER))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    status_dot(ui, summary.tone.color());
                    let label = ui.label(medium(summary.text.as_str()));
                    if let Some(absolute) = &summary.tooltip {
                        label.on_hover_text(absolute);
                    }
                    if let Some(CredentialRef::Env { var }) =
                        slot.as_ref().map(|slot| &slot.storage)
                    {
                        ui.label(muted(format!("${var}")));
                    }
                });
                if let Some(note) = summary.note {
                    ui.add(egui::Label::new(muted(note)).wrap());
                }
                if slot.as_ref().is_some_and(|slot| slot.sdk.is_some()) {
                    crate::core_client::features::settings::sandbox_level_note(
                        ui,
                        ctx.cache().tool_sandbox,
                    );
                }
                outcome = self.account_actions(ui, ctx, account, slot.as_ref(), login, &shared);
                if let Some(name) = account.profile {
                    self.login_panel(ui, ctx, LoginTarget::Profile(name));
                    if !self.message.is_empty() {
                        ui.add(egui::Label::new(muted(self.message.as_str())).wrap());
                    }
                }
            });
        outcome
    }

    /// The Account card of an Add form whose provider signs in before it is saved: the sign-in is
    /// kept by the core for the form, and the save takes it. Nothing is written until Save.
    fn draft_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        form: &DraftForm,
    ) -> Option<AccountAction> {
        let state = self.draft_state(form.serial);
        let (tone, text) = match state {
            DraftState::Signed => (Tone::Ok, SIGNED_IN_NOT_SAVED),
            DraftState::None | DraftState::Signing => (Tone::Off, "Not signed in"),
        };
        soft_frame(palette().SURFACE_RAISED)
            .stroke(egui::Stroke::new(1.0, palette().BORDER))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    status_dot(ui, tone.color());
                    ui.label(medium(text));
                });
                let again = state == DraftState::Signed;
                let codex = form.method == LoginMethod::Codex;
                let enabled = form.input.is_some()
                    && state != DraftState::Signing
                    && !self.login_active()
                    && !self.running();
                // A Codex sign-in has its one button, whatever its state.
                let (button, name) = if codex {
                    (
                        egui::Button::new(CONTINUE_WITH_CHATGPT),
                        CONTINUE_WITH_CHATGPT,
                    )
                } else {
                    let (label, name) = if again {
                        ("Sign in again", "Sign in again")
                    } else {
                        ("Sign in", "Sign in to Claude")
                    };
                    let mut button = egui::Button::new(icons::with_icon(icons::SIGN_IN, label));
                    if !again {
                        button = button.fill(palette().ACCENT);
                    }
                    (button, name)
                };
                let sign_in = ui.add_enabled(enabled, button);
                accessible(&sign_in, name);
                if form.input.is_none() {
                    sign_in.clone().on_disabled_hover_text(if codex {
                        NAME_FIRST
                    } else {
                        NAME_AND_ADDRESS_FIRST
                    });
                }
                if sign_in.clicked()
                    && let Some(input) = form.input.clone()
                {
                    self.message.clear();
                    self.start_draft_login(ctx, form.serial, input);
                }
                self.login_panel(ui, ctx, LoginTarget::Draft(form.serial));
                if again {
                    ui.add(egui::Label::new(muted(KEPT_UNTIL_SAVE)).wrap());
                } else if !self.message.is_empty() {
                    ui.add(egui::Label::new(muted(self.message.as_str())).wrap());
                } else if state == DraftState::None {
                    let before = if codex {
                        ADDED_ON_SAVE
                    } else {
                        SIGN_IN_BEFORE_SAVE
                    };
                    ui.add(egui::Label::new(muted(before)).wrap());
                }
            });
        None
    }

    /// What a provider that signs in on the Agent SDK offers in its Account card: Sign in when
    /// it can, or the way to what sets it up. It never offers a key, a Sign out or a delete: no
    /// keychain entry is behind it.
    fn sdk_actions(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        name: &str,
        slot: &CredentialSlot,
        sdk: SdkSlotView,
    ) -> Option<AccountAction> {
        if sdk.problem.is_some() {
            return None;
        }
        if sdk.source == SdkSlotSource::ConfigFile {
            let open = ui.button(icons::with_icon(icons::FILE_TEXT, "Open Config file"));
            accessible(&open, "Open Config file");
            return open.clicked().then_some(AccountAction::OpenConfigFile);
        }
        let present = matches!(slot.state, CredentialState::Present { .. });
        let enabled = !self.login_active() && !self.held();
        let text = if present { "Sign in again" } else { "Sign in" };
        let mut button = egui::Button::new(icons::with_icon(icons::SIGN_IN, text));
        if !present {
            button = button.fill(palette().ACCENT);
        }
        let sign_in = ui.add_enabled(enabled, button);
        accessible(&sign_in, "Sign in to Claude");
        if sign_in.clicked() {
            self.start_login(ctx, name);
        }
        None
    }

    fn account_actions(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        account: &Account<'_>,
        slot: Option<&CredentialSlot>,
        login: Option<LoginMethod>,
        shared: &[String],
    ) -> Option<AccountAction> {
        let busy = self.held();
        let mut outcome = None;
        let Some((name, slot)) = account.profile.zip(slot) else {
            // No credential can be asked about here: the provider is being saved, or it is new
            // and signs in after it is saved (a new Claude or Codex one has `draft_card`). A
            // Codex button stays in place, off, until the saved provider can be asked about.
            if login == Some(LoginMethod::Codex) {
                let sign_in = ui.add_enabled(false, egui::Button::new(CONTINUE_WITH_CHATGPT));
                accessible(&sign_in, CONTINUE_WITH_CHATGPT);
            } else if login.is_some() {
                let enabled = account.savable && self.can_start_login();
                let sign_in = ui.add_enabled(
                    enabled,
                    egui::Button::new(icons::with_icon(icons::SIGN_IN, "Save & sign in"))
                        .fill(palette().ACCENT),
                );
                accessible(&sign_in, "Save & sign in");
                sign_in
                    .clone()
                    .on_hover_text(SIGN_IN_HOVER)
                    .on_disabled_hover_text(SIGN_IN_HOVER);
                if sign_in.clicked() {
                    outcome = Some(AccountAction::SaveAndSignIn);
                }
            } else {
                ui.add(egui::Label::new(muted("Save to add an API key")).wrap());
            }
            return outcome;
        };
        if let Some(sdk) = slot.sdk {
            return self.sdk_actions(ui, ctx, name, slot, sdk);
        }
        let present = matches!(slot.state, CredentialState::Present { .. });
        let keyring = matches!(slot.storage, CredentialRef::Keyring { .. });
        let mut ask_delete = false;
        ui.horizontal_wrapped(|ui| {
            if let Some(method) = login {
                let codex = method == LoginMethod::Codex;
                let enabled = !self.login_active() && !busy;
                let sign_in = if codex {
                    ui.add_enabled(enabled, egui::Button::new(CONTINUE_WITH_CHATGPT))
                } else {
                    let text = if present { "Sign in again" } else { "Sign in" };
                    ui.add_enabled(
                        enabled,
                        egui::Button::new(icons::with_icon(icons::SIGN_IN, text)),
                    )
                };
                if codex {
                    accessible(&sign_in, CONTINUE_WITH_CHATGPT);
                } else {
                    accessible(&sign_in, &format!("Sign in to {}", method_label(method)));
                }
                if sign_in.clicked() {
                    self.start_login(ctx, name);
                }
            }
            if keyring && present && login.is_some() {
                let out = ui.add_enabled(
                    !busy,
                    egui::Button::new(
                        egui::RichText::new(icons::with_icon(icons::SIGN_OUT, "Sign out"))
                            .color(palette().ERROR_FG),
                    ),
                );
                accessible(&out, "Sign out");
                ask_delete |= out.clicked();
            }
        });
        if present && login == Some(LoginMethod::Codex) {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = SP_1;
                ui.label(muted("Using ChatGPT plan \u{b7}"));
                manage_usage_link(ui);
            });
        }
        // A Cursor profile signs in with a dashboard API key too (the core exchanges it); the
        // other logins have no key to type.
        if keyring && (login.is_none() || login == Some(LoginMethod::Cursor)) {
            let typed = self.keys.entry(name.to_owned()).or_default();
            let hint = if present {
                API_KEY_STORED_HINT
            } else {
                API_KEY_EMPTY_HINT
            };
            let mut store = false;
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(typed)
                        .password(true)
                        .hint_text(hint)
                        .desired_width((ui.available_width() - 150.0).max(80.0)),
                );
                let empty = typed.trim().is_empty();
                let button = ui.add_enabled(
                    !empty && !busy,
                    egui::Button::new(icons::with_icon(icons::KEY, "Save key")),
                );
                accessible(&button, "Save API key");
                let button = button
                    .on_hover_text("Save API key")
                    .on_disabled_hover_text("Save API key");
                store = button.clicked();
            });
            if store {
                let value = SecretValue::new(std::mem::take(typed));
                let id = new_operation();
                self.send(
                    ctx,
                    id.clone(),
                    AuthOperationKind::SaveApiKey,
                    Some(name.to_owned()),
                    AuthCommand::SaveApiKey(SaveApiKey {
                        operation_id: id,
                        profile: name.to_owned(),
                        value,
                    }),
                );
            }
            if present && login.is_none() {
                let remove = ui.add_enabled(
                    !busy,
                    egui::Button::new(
                        egui::RichText::new(icons::with_icon(icons::TRASH, "Remove key"))
                            .color(palette().ERROR_FG),
                    ),
                );
                accessible(&remove, "Remove key");
                ask_delete |= remove.clicked();
            }
        }
        if ask_delete {
            self.confirm_delete = Some(name.to_owned());
        }
        if self.confirm_delete.as_deref() == Some(name) {
            self.confirm_credential_delete(ui, ctx, name, slot, login.is_some(), shared);
        }
        outcome
    }

    /// The question before a credential is deleted. A keychain entry can be named by several
    /// providers, so what else loses it is said before it is gone.
    fn confirm_credential_delete(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        name: &str,
        slot: &CredentialSlot,
        sign_in: bool,
        shared: &[String],
    ) {
        let busy = self.held();
        let CredentialRef::Keyring { account: key, .. } = &slot.storage else {
            self.confirm_delete = None;
            return;
        };
        let entry = format!("credential store account {key}");
        let codex = slot.login == Some(LoginMethod::Codex);
        let (question, confirm) = if codex {
            (
                "Sign out of ChatGPT for this provider?".to_owned(),
                "Confirm sign out",
            )
        } else if sign_in {
            (format!("Sign out of {name}?"), "Confirm sign out")
        } else {
            (
                format!("Remove the API key of {name}?"),
                "Confirm remove key",
            )
        };
        let mut delete = false;
        egui::Frame::new()
            .fill(palette().WARNING_SURFACE)
            .corner_radius(egui::CornerRadius::same(R_MD))
            .inner_margin(egui::Margin::same(SP_2 as i8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(medium(question).color(palette().WARNING_FG));
                let consequence = if codex {
                    "evorch revokes its access. Your registration is kept, so you can continue with ChatGPT later.".to_owned()
                } else {
                    format!(
                        "This deletes the stored credential ({entry}); the provider stays configured."
                    )
                };
                ui.add(egui::Label::new(muted(consequence)).wrap());
                if !shared.is_empty() {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "Also used by {}: they lose it too.",
                                shared.join(", ")
                            ))
                            .color(palette().WARNING_FG),
                        )
                        .wrap(),
                    );
                }
                ui.horizontal(|ui| {
                    delete = ui.add_enabled(!busy, egui::Button::new(confirm)).clicked();
                    if ui.button("Keep credential").clicked() {
                        self.confirm_delete = None;
                    }
                });
            });
        if delete {
            self.confirm_delete = None;
            let id = new_operation();
            self.send(
                ctx,
                id.clone(),
                AuthOperationKind::DeleteCredential,
                Some(name.to_owned()),
                // What the question said, as it said it: the core deletes only if it still holds.
                AuthCommand::DeleteCredential(DeleteCredential {
                    operation_id: id,
                    profile: name.to_owned(),
                    account: key.clone(),
                    shared_with: shared.to_vec(),
                }),
            );
        }
    }

    /// The browser login of `profile`, while one is running: its link, the box for what the
    /// browser ended on when it is not on the core's machine, and Cancel.
    fn login_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &mut FeatureContext<'_>,
        target: LoginTarget<'_>,
    ) {
        let Some(session) = self.session.as_ref().filter(|s| match target {
            LoginTarget::Profile(profile) => s.draft.is_none() && s.profile == profile,
            LoginTarget::Draft(serial) => s.draft == Some(serial),
        }) else {
            return;
        };
        let id = session.id.clone();
        ui.separator();
        let Some(view) = session.view.clone() else {
            ui.label("Preparing browser sign-in…");
            return;
        };
        ui.label(medium(format!(
            "{} sign-in ({})",
            view.profile,
            method_label(view.method)
        )));
        let sdk = view.method == LoginMethod::ClaudeAgentSdk;
        let completing = view.phase == LoginPhase::Completing;
        match view.phase {
            LoginPhase::Completing if sdk => {
                ui.horizontal(|ui| {
                    spinner(ui);
                    ui.label(CHECKING_ACCOUNT);
                });
            }
            LoginPhase::Completing => {
                ui.label("Completing sign-in…");
            }
            LoginPhase::Settled => {
                ui.label("Sign-in finished.");
            }
            LoginPhase::Waiting => {
                let codex = view.method == LoginMethod::Codex;
                if let Some(url) = &view.authorize_url {
                    ui.label("Waiting for browser sign-in…");
                    if codex {
                        ui.add(egui::Label::new(muted(CODEX_BROWSER_STEPS)).wrap());
                    }
                    if sdk {
                        ui.add(egui::Label::new(muted(SDK_BROWSER_STEPS)).wrap());
                    }
                    ui.horizontal(|ui| {
                        let open = ui.add_enabled(
                            is_web_url(url),
                            egui::Button::new(icons::with_icon(
                                icons::ARROW_SQUARE_OUT,
                                "Open login page",
                            )),
                        );
                        accessible(&open, "Open login page");
                        if open.clicked() {
                            open_web_url(ui.ctx(), egui::OpenUrl::new_tab(url.clone()));
                        }
                        let copy = ui.button(icons::with_icon(icons::COPY, "Copy link"));
                        accessible(&copy, "Copy link");
                        if copy.clicked() {
                            ui.ctx().copy_text(url.clone());
                        }
                    });
                }
                if view.accepts_input {
                    let (about, hint) = if codex {
                        (
                            Some(
                                "The browser callback completes sign-in automatically when the browser runs on the core's machine. Otherwise paste the final callback URL below.",
                            ),
                            CODEX_PASTE_HINT,
                        )
                    } else if sdk {
                        // The page shows a code to paste: nothing completes on its own.
                        (None, SDK_PASTE_HINT)
                    } else {
                        (
                            Some(
                                "The browser callback completes sign-in automatically when the browser runs on the core's machine. Otherwise paste the authorization code or final callback URL below.",
                            ),
                            "Authorization code / callback URL",
                        )
                    };
                    if let Some(about) = about {
                        ui.add(egui::Label::new(muted(about)).wrap());
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.paste)
                            .password(true)
                            .hint_text(hint),
                    );
                    if ui
                        .add_enabled(
                            !self.paste.trim().is_empty(),
                            egui::Button::new("Complete sign-in"),
                        )
                        .clicked()
                    {
                        let input = SecretValue::new(std::mem::take(&mut self.paste));
                        let tag = self.tag(Pending::Command(Sent::Login(id.clone())));
                        ctx.command(
                            tag,
                            Command::Auth(AuthCommand::SubmitLoginInput(SubmitLoginInput {
                                login_id: id.clone(),
                                input,
                            })),
                        );
                    }
                }
            }
        }
        // The core takes no cancel once it holds the code of an Agent SDK sign-in.
        let cancel = ui.add_enabled(!(sdk && completing), egui::Button::new("Cancel sign-in"));
        if cancel.clicked() {
            // A Codex sign-in of a form is unbound from it at once: the core may already keep it
            // (the end has not arrived), and that end must not sign the form in.
            if matches!(target, LoginTarget::Draft(_)) && view.method == LoginMethod::Codex {
                self.discard_draft(ctx);
                return;
            }
            let tag = self.tag(Pending::Command(Sent::Login(id.clone())));
            ctx.command(
                tag,
                Command::Auth(AuthCommand::CancelLogin(CancelLogin { login_id: id })),
            );
        }
    }
}

/// A provider as its Account card needs to know it.
pub(super) struct Account<'a> {
    /// Only an attached, saved provider may look up a credential or sign-in panel by name.
    pub profile: Option<&'a str>,
    /// Sign-in method for a draft (which has no credential slot).
    pub login: Option<LoginMethod>,
    /// Whether the provider policy allows a save followed by sign-in.
    pub savable: bool,
    /// The Add form of a provider that signs in before it is saved.
    pub draft: Option<DraftForm>,
}

/// The Add form an Account card is drawn for.
pub(super) struct DraftForm {
    /// Tells the form from the ones opened before and after it.
    pub serial: u64,
    /// The sign-in the provider of the form makes.
    pub method: LoginMethod,
    /// What the core is told of the provider to judge the sign-in; none until the form has a name
    /// (and an address, for a kind that has one).
    pub input: Option<ProviderInput>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AccountAction {
    /// Save the provider, then sign in to it once the save has worked.
    SaveAndSignIn,
    /// Open the Config file (an Agent SDK provider set up there).
    OpenConfigFile,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Ok,
    Warn,
    Error,
    Off,
}

impl Tone {
    fn color(self) -> egui::Color32 {
        match self {
            Self::Ok => palette().SUCCESS,
            Self::Warn => palette().WARNING,
            Self::Error => palette().ERROR,
            Self::Off => palette().TEXT_MUTED,
        }
    }
}

struct Summary {
    tone: Tone,
    text: String,
    /// The absolute expiry, for the tooltip.
    tooltip: Option<String>,
    note: Option<&'static str>,
}

/// What an Agent SDK provider's slot reads as: why it cannot sign in from here, where it is set
/// up, or whether its sign-in is there.
fn sdk_summary(slot: &CredentialSlot, sdk: SdkSlotView) -> Summary {
    let line = |tone, text: &str, note| Summary {
        tone,
        text: text.into(),
        tooltip: None,
        note,
    };
    if let Some(problem) = sdk.problem {
        return match problem {
            SdkProblem::NoBundledClaudeCode => line(
                Tone::Error,
                "Claude sign-in is not available in this build",
                Some("Use the Nix build of evorch."),
            ),
            SdkProblem::UnsupportedPlatform => line(
                Tone::Error,
                "Claude sign-in is not available on this system",
                Some("It needs Linux x86_64 or macOS on Apple silicon."),
            ),
            SdkProblem::BindingLost => line(
                Tone::Error,
                "The sign-in record is missing",
                Some("To use a different account, add a new provider."),
            ),
            SdkProblem::RecordUnreadable => line(
                Tone::Error,
                "The sign-in record is unreadable",
                Some("Add a new provider to sign in."),
            ),
        };
    }
    if sdk.source == SdkSlotSource::ConfigFile {
        return line(
            Tone::Off,
            "Set up in the config file",
            Some("This provider uses sdk_live from config.toml."),
        );
    }
    match slot.state {
        CredentialState::Present { .. } => line(Tone::Ok, "Signed in", None),
        CredentialState::Unknown => line(Tone::Off, "Not checked", None),
        CredentialState::Missing | CredentialState::Unavailable => {
            line(Tone::Off, "Not signed in", None)
        }
    }
}

/// What a provider's credential reads as: a dot's tone and a sentence.
fn summary(
    slot: Option<&CredentialSlot>,
    status_known: bool,
    login: Option<LoginMethod>,
    saved: bool,
    now: u64,
) -> Summary {
    let plain = |tone, text: String| Summary {
        tone,
        text,
        tooltip: None,
        note: None,
    };
    let Some(slot) = slot else {
        return plain(
            Tone::Off,
            match (saved, status_known, login) {
                (false, _, Some(_)) => "Not signed in",
                (false, _, None) => "No API key stored yet",
                (true, false, _) => "Checking credentials…",
                (true, true, _) => "Not checked",
            }
            .into(),
        );
    };
    if let Some(sdk) = slot.sdk {
        return sdk_summary(slot, sdk);
    }
    match slot.state {
        CredentialState::Unknown => plain(Tone::Off, "Not checked".into()),
        CredentialState::Missing => match (&slot.storage, slot.login) {
            (CredentialRef::Env { var }, _) => plain(
                Tone::Error,
                format!("Environment variable {var} is not set"),
            ),
            (_, Some(_)) => plain(Tone::Off, "Not signed in".into()),
            _ => plain(Tone::Error, "API key missing".into()),
        },
        CredentialState::Present {
            expires_at_unix: Some(at),
        } => {
            let (text, tooltip) = token_expiry(at, now);
            let expired = at <= now;
            Summary {
                tone: if expired { Tone::Warn } else { Tone::Ok },
                text,
                tooltip,
                note: expired.then_some("Token expired; it will renew automatically when used."),
            }
        }
        CredentialState::Present {
            expires_at_unix: None,
        } if slot.login.is_some() => plain(Tone::Ok, "Signed in".into()),
        CredentialState::Present {
            expires_at_unix: None,
        } => plain(
            Tone::Ok,
            match slot.storage {
                CredentialRef::Env { .. } => "Set",
                CredentialRef::Keyring { .. } => "Stored",
            }
            .into(),
        ),
        CredentialState::Unavailable => {
            plain(Tone::Error, "Unreadable (is the keychain locked?)".into())
        }
    }
}

impl AuthFeature {
    pub(super) fn reset(&mut self) {
        self.status = None;
        self.distrust();
        self.status_in_flight = false;
        self.login_in_flight = false;
        self.login_stale = self.session.is_some();
        if let Some(session) = &mut self.session {
            session.view = None;
        }
        self.pending.retain(|_, pending| {
            matches!(
                pending,
                Pending::Command(_) | Pending::Cloud(cloud_token::Pending::Command(_))
            )
        });
        self.cloud.reset();
        for (id, view) in &self.operations {
            if !view.operation.state.is_final() && !self.lost.contains(id) {
                self.to_check.insert(id.clone());
            }
        }
    }

    pub(super) fn event(&mut self, event: &UiEvent) {
        if let Some(tag) = self.cloud.event(event) {
            self.pending.remove(&tag);
        }
        match event {
            UiEvent::Auth(AuthEvent::CredentialStatusChanged { .. }) => self.status_stale = true,
            UiEvent::Auth(AuthEvent::LoginChanged { login_id }) => {
                if self.session.as_ref().is_some_and(|s| &s.id == login_id) {
                    self.login_stale = true;
                }
            }
            UiEvent::Auth(AuthEvent::AuthOperationCompleted { operation }) => {
                self.operation_update(operation.clone());
            }
            _ => {}
        }
    }

    pub(super) fn reply(&mut self, tag: u64, reply: FeatureReply) {
        let Some(pending) = self.pending.remove(&tag) else {
            return;
        };
        match (pending, reply) {
            (Pending::Cloud(cloud), reply) => match self.cloud.reply(cloud, reply) {
                cloud_token::Tags::Unchanged => {}
                cloud_token::Tags::Keep(cloud) => {
                    self.pending.insert(tag, Pending::Cloud(cloud));
                }
                cloud_token::Tags::Release(tag) => {
                    self.pending.remove(&tag);
                }
            },
            (
                Pending::Status {
                    after_refresh,
                    generation,
                },
                FeatureReply::Query(result),
            ) => {
                self.status_in_flight = false;
                // Only a status asked after the latest refresh finished proves anything.
                let current = after_refresh && generation == self.generation;
                match result {
                    Ok(QueryReply::Auth(AuthReply::Status(status))) => {
                        self.status = Some(status);
                        if current {
                            self.trusted = true;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.message = error.message;
                        self.status_stale = true;
                        self.awaiting_status |= current;
                    }
                }
            }
            (Pending::Operation(id), FeatureReply::Query(result)) => match result {
                Ok(QueryReply::Auth(AuthReply::Operation(view))) => self.operation_update(view),
                Ok(_) => {}
                Err(error) if error.code == Some(ErrorCode::NotFound) => self.operation_lost(&id),
                Err(error) => self.message = error.message,
            },
            (Pending::Login(id), FeatureReply::Query(result)) => {
                self.login_in_flight = false;
                match result {
                    Ok(QueryReply::Auth(AuthReply::Login(view))) => {
                        let ended = view.phase == LoginPhase::Settled;
                        if let Some(session) = self.session.as_mut().filter(|s| s.id == id) {
                            session.view = Some(view);
                        }
                        if ended {
                            self.to_check.insert(id);
                        }
                    }
                    Ok(_) => {}
                    // `not_found` is not "lost": a login still being prepared has
                    // no session yet (the core announces it with `login_changed`,
                    // which asks for it again). Only the operation tells: it is
                    // asked for, and only an operation the core does not know
                    // either is lost.
                    Err(error) => {
                        if error.code != Some(ErrorCode::NotFound) {
                            self.message = error.message;
                        }
                        self.to_check.insert(id);
                    }
                }
            }
            (Pending::Command(Sent::Operation(id)), FeatureReply::Command(result)) => {
                match result {
                    Ok(reply) => {
                        if let Some(CommandResult::Auth(AuthResult::Operation(view))) =
                            reply.result.map(|boxed| *boxed)
                        {
                            let login = view.kind == AuthOperationKind::Login
                                && !view.operation.state.is_final();
                            let profile = self
                                .operations
                                .get(&id)
                                .and_then(|known| known.profile.clone())
                                .or_else(|| view.profile.clone())
                                .unwrap_or_default();
                            let draft = self
                                .draft
                                .as_ref()
                                .filter(|draft| draft.id == id)
                                .map(|draft| draft.serial);
                            self.operation_update(view);
                            if login {
                                self.session = Some(Session {
                                    id,
                                    profile,
                                    draft,
                                    view: None,
                                });
                                self.login_stale = true;
                            }
                        }
                    }
                    Err(error) => {
                        self.message = error.message.clone();
                        if error.outcome_unknown {
                            self.to_check.insert(id);
                        } else {
                            self.operations.remove(&id);
                            if self.draft.as_ref().is_some_and(|draft| draft.id == id) {
                                self.draft = None;
                            }
                        }
                    }
                }
            }
            (Pending::Command(Sent::Login(id)), FeatureReply::Command(result)) => match result {
                Ok(reply) => match reply.result.map(|boxed| *boxed) {
                    Some(CommandResult::Auth(AuthResult::LoginInput(
                        LoginInputOutcome::Accepted,
                    ))) => {
                        self.message = "Code accepted. Completing sign-in…".into();
                        self.login_stale = true;
                    }
                    Some(CommandResult::Auth(AuthResult::LoginInput(
                        LoginInputOutcome::Rejected { reason },
                    ))) => {
                        let method = self
                            .session
                            .as_ref()
                            .and_then(|session| session.view.as_ref())
                            .map(|view| view.method);
                        self.message = rejection_label(reason, method).into();
                        self.login_stale = true;
                    }
                    Some(CommandResult::Auth(AuthResult::Operation(view))) => {
                        self.operation_update(view);
                    }
                    _ => {}
                },
                Err(error) => {
                    self.message = error.message;
                    self.to_check.insert(id);
                }
            },
            _ => {}
        }
    }

    /// `shown`: the Providers section is open. The credential status is read for it; a login
    /// being completed and the operations whose end was not seen are looked up whatever is shown,
    /// so a sign-in does not stall behind a closed modal.
    pub(super) fn maintain(
        &mut self,
        ctx: &mut FeatureContext<'_>,
        shown: bool,
        auto_refresh: bool,
    ) {
        if auto_refresh && shown && !self.trusted && self.trusting.is_none() && !self.running() {
            self.refresh(ctx);
        }
        if shown && self.status_stale && !self.status_in_flight {
            self.status_stale = false;
            self.status_in_flight = true;
            let after_refresh = std::mem::take(&mut self.awaiting_status);
            let generation = self.generation;
            let tag = self.tag(Pending::Status {
                after_refresh,
                generation,
            });
            ctx.query(tag, Query::Auth(AuthQuery::GetCredentialStatus {}));
        }
        if self.login_stale && !self.login_in_flight {
            if let Some(session) = &self.session {
                let id = session.id.clone();
                self.login_stale = false;
                self.login_in_flight = true;
                let tag = self.tag(Pending::Login(id.clone()));
                ctx.query(tag, Query::Auth(AuthQuery::GetLogin { login_id: id }));
            } else {
                self.login_stale = false;
            }
        }
        for id in std::mem::take(&mut self.to_check) {
            let tag = self.tag(Pending::Operation(id.clone()));
            ctx.query(
                tag,
                Query::Auth(AuthQuery::GetAuthOperation { operation_id: id }),
            );
        }
    }
}

#[cfg(test)]
mod tests;
