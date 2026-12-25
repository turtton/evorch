//! The sign-in of a managed profile (ADR 0048, sign-in).
//!
//! The pinned Claude Code's own `auth login --claudeai` runs in the same sandbox, behind the same
//! relay and under the same ledger and guard as an inference launch (a `login` launch of the
//! bridge, `bridge.mjs`), over a **staging store** that is a directory of this attempt only. The
//! person signs in in a browser and pastes the code the page shows; the code goes to the CLI's
//! stdin through the bridge, and the CLI's own exchange with the service writes the credential
//! into the staging store. Nothing of the CLI's text leaves the bridge: the host gets the
//! authorization URL (after a closed rule) and one of four codes for the end.
//!
//! Then the credential is shown to the service once more: it is moved (one `renameat`, by
//! descriptor) into a check store, and a launch of Claude Code over it that sends no input
//! reports who the service says the bearer belongs to, as a run's launch does. That launch is
//! judged by the same rules (plan login, Extra Usage off) and bound to no account: the account
//! it finds is the one a profile is bound to ([`super::managed`]).
//!
//! The relay sockets of the two launches are in a short directory of their own
//! ([`super::relay_area`]): a unix socket path is at most 107 bytes, and the staging area is below
//! the config directory.
//!
//! One sign-in at a time in the whole core ([`super::resident::ResidentPermit::sign_in`]), over
//! the login tree and then the check tree, which never exist together. A tree that cannot be
//! confirmed gone keeps the slot until the core restarts.

use std::{
    ffi::OsStr,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
    time::Duration,
};

use sandbox::SpawnLedger;

use super::{
    auth::{AccountId, AuthRefusal, LiveProfile},
    bundle::BridgeBundle,
    managed::{CommitError, ManagedProfile, STAGING_PREFIX, is_host_name, remove_tree},
    protocol::{BridgeFrame, LoginCodeText, LoginOutcome},
    relay_area::RelayArea,
    resident::{ResidentPermit, SignInSlotRefused},
    session::{AuxiliaryLaunch, BridgeConfig, BridgeError, BridgeSession, create_private_dir},
};

/// How long the CLI has to print its authorization URL.
pub const URL_DEADLINE: Duration = Duration::from_secs(60);
/// How long the CLI has, after the code was handed to it, to end (its exchange with the service).
pub const EXCHANGE_DEADLINE: Duration = Duration::from_secs(60);
/// How long the check of the new credential has, from its launch to its `ready`.
pub const CHECK_DEADLINE: Duration = Duration::from_secs(75);

const CREDENTIALS: &str = ".credentials.json";
/// The CLI is given a model name and a prompt only because a launch needs them; the check sends
/// no input, so neither reaches the service. The name is an alias the CLI lists itself: a model
/// of the host's own choosing would be added to the list the CLI reports.
const CHECK_MODEL: &str = "sonnet";
const CHECK_PROMPT: &str = "sign-in check";

/// What a sign-in is made of.
#[derive(Clone)]
pub struct SignInConfig {
    pub(super) bundle: BridgeBundle,
    /// The managed root ([`super::managed::managed_root`]): the attempt's staging area is made
    /// directly below it, under a name the host chooses at random. It belongs to no profile, so
    /// a sign-in can be made before the provider has a name.
    pub(super) root: PathBuf,
    pub(super) ledger: SpawnLedger,
    #[cfg(feature = "live-test-endpoints")]
    pub(super) redirect: Option<super::session::LoopbackUpstream>,
}

impl SignInConfig {
    pub fn new(bundle: BridgeBundle, root: PathBuf, ledger: SpawnLedger) -> Self {
        Self {
            bundle,
            root,
            ledger,
            #[cfg(feature = "live-test-endpoints")]
            redirect: None,
        }
    }

    /// Sends the sign-in and its check to a loopback stand-in of the official hosts. Tests only.
    #[cfg(feature = "live-test-endpoints")]
    #[must_use]
    pub fn redirected_to(mut self, upstream: super::session::LoopbackUpstream) -> Self {
        self.redirect = Some(upstream);
        self
    }

    /// The same sign-in over another managed root. Tests only.
    #[cfg(feature = "live-test-endpoints")]
    #[must_use]
    pub fn with_root(mut self, root: PathBuf) -> Self {
        self.root = root;
        self
    }

    fn profile(&self, store: PathBuf) -> LiveProfile {
        let profile = LiveProfile::probing(store);
        #[cfg(feature = "live-test-endpoints")]
        if let Some(upstream) = &self.redirect {
            return profile.redirected_to(upstream.clone());
        }
        super::redirect_for_tests(profile)
    }
}

/// Why a pasted input does not go to the CLI. Decided by the host before anything is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InputRejection {
    #[error("the input is not an authorization code: it is `<code>#<state>`")]
    Malformed,
    #[error("the input belongs to another sign-in")]
    StateMismatch,
}

/// Why a sign-in did not complete. Never carries a code, a token or the CLI's text.
#[derive(Debug, thiserror::Error)]
pub enum SignInError {
    #[error("another sign-in is in progress")]
    Busy,
    #[error("evorch has to restart before a sign-in can start again")]
    NeedsRestart,
    #[error("the sign-in area could not be prepared")]
    Staging(#[source] std::io::Error),
    #[error("the sign-in could not start")]
    Launch(#[source] BridgeError),
    #[error("the sign-in page did not come in time")]
    NoLoginPage,
    #[error(transparent)]
    Input(#[from] InputRejection),
    #[error("the code was not accepted")]
    Rejected,
    #[error("the service could not be reached")]
    Network,
    #[error("the sign-in did not complete")]
    CliFailed,
    #[error("the sign-in did not end in time")]
    Timeout,
    #[error("the sign-in made no credential to check")]
    NoCredential,
    #[error("the new credential was refused: {0}")]
    Refused(AuthRefusal),
    #[error("the new credential could not be checked")]
    CheckFailed(#[source] BridgeError),
    #[error("the processes of the sign-in could not be confirmed stopped")]
    NotStopped,
}

/// The account the service showed for a new credential, with the Extra Usage rule and the plan
/// rule already applied, and the models the CLI offered in the same launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub account: AccountId,
    pub models: Vec<String>,
}

/// What decides whether a pasted input belongs to one attempt: its `state`, when the page URL
/// carried one (the first shape; the second shape of the pinned 2.1.355 carries none and the CLI
/// alone verifies `<code>#<state>`).
#[derive(Debug, Clone)]
pub struct InputCheck {
    state: Option<String>,
}

impl InputCheck {
    /// [`SignInAttempt::check_input`].
    ///
    /// # Errors
    /// [`InputRejection`].
    pub fn check(&self, input: &str) -> Result<(), InputRejection> {
        check_input(input.trim(), self.state.as_deref())
    }
}

/// One sign-in. The login tree and the check tree are made one after the other; the slot of the
/// core is held until [`Self::release`].
pub struct SignInAttempt {
    config: SignInConfig,
    staging: PathBuf,
    url: String,
    state: Option<String>,
    login: Option<BridgeSession>,
    /// The short private directory of the relay sockets of the login and of the check.
    relay: RelayArea,
    /// The permit of the tree that was confirmed gone, ready for the next tree.
    permit: Option<ResidentPermit>,
    code_taken: bool,
    /// Set when a tree of this attempt could not be confirmed gone.
    unconfirmed: bool,
}

impl SignInAttempt {
    /// Takes the slot, makes the staging area, launches the login and waits for the page.
    ///
    /// # Errors
    /// [`SignInError`]; nothing is left running or on disk unless [`SignInError::NotStopped`].
    pub async fn begin(config: SignInConfig) -> Result<Self, SignInError> {
        let permit = ResidentPermit::sign_in().map_err(|refused| match refused {
            SignInSlotRefused::Busy => SignInError::Busy,
            SignInSlotRefused::NeedsRestart => SignInError::NeedsRestart,
        })?;
        let relay = RelayArea::make().map_err(SignInError::Staging)?;
        let staging = config
            .root
            .join(format!("{STAGING_PREFIX}{}", random_hex()?));
        // An existing root is left as it is; a missing one is made private, with its missing
        // parents.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&config.root)
            .map_err(SignInError::Staging)?;
        std::fs::create_dir(&staging).map_err(SignInError::Staging)?;
        let staged = (|| {
            for child in ["cli", "cfg"] {
                create_private_dir(&staging.join(child))?;
            }
            std::fs::set_permissions(
                &staging,
                std::os::unix::fs::PermissionsExt::from_mode(0o700),
            )
        })();
        if let Err(error) = staged {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(SignInError::Staging(error));
        }
        let mut launch = BridgeConfig::live(
            config.bundle.clone(),
            staging.clone(),
            CHECK_MODEL.to_owned(),
            CHECK_PROMPT.to_owned(),
            Vec::new(),
            config.ledger.clone(),
            config.profile(staging.join("cli")),
        );
        launch.login = true;
        launch.relay_socket = Some(relay.socket("l.sock"));
        launch.config_dir = Some(staging.join("cfg"));
        let mut session = match BridgeSession::start_admitted(launch, permit).await {
            Ok(session) => session,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(SignInError::Launch(error));
            }
        };
        let page = tokio::time::timeout(URL_DEADLINE, session.next_frame()).await;
        let url = match page {
            Ok(Ok(BridgeFrame::LoginUrl { url })) => url,
            _ => {
                let stopped = stop(&mut session).await;
                return Err(Self::ended(&staging, stopped, SignInError::NoLoginPage));
            }
        };
        let Some(state) = page_state(&url) else {
            let stopped = stop(&mut session).await;
            return Err(Self::ended(&staging, stopped, SignInError::NoLoginPage));
        };
        Ok(Self {
            config,
            staging,
            url,
            state,
            login: Some(session),
            relay,
            permit: None,
            code_taken: false,
            unconfirmed: false,
        })
    }

    fn ended(staging: &Path, stopped: bool, error: SignInError) -> SignInError {
        if stopped {
            let _ = std::fs::remove_dir_all(staging);
            error
        } else {
            SignInError::NotStopped
        }
    }

    /// The page the person signs in on.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The staging area of this attempt, for a test that looks at what the CLI left in it.
    #[cfg(feature = "live-test-endpoints")]
    pub fn staging_for_tests(&self) -> &Path {
        &self.staging
    }

    /// Whether `input` can be what the page showed: `<code>#<state>` with this attempt's state.
    /// Decided here, so that an input of another sign-in never reaches the CLI. When the page URL
    /// carried no state (the second shape), only the shape of the input is checked here.
    ///
    /// # Errors
    /// [`InputRejection`].
    pub fn check_input(&self, input: &str) -> Result<(), InputRejection> {
        check_input(input.trim(), self.state.as_deref())
    }

    /// The check of [`Self::check_input`] without the attempt, for a caller that keeps the
    /// attempt behind a lock while it waits.
    pub fn input_check(&self) -> InputCheck {
        InputCheck {
            state: self.state.clone(),
        }
    }

    /// Resolves when the login tree ends on its own while it waits for the code (its pipe
    /// closes or breaks). The CLI sends nothing while it waits, so this reads no frame that
    /// matters: dropping the future loses nothing, and [`Self::exchange`] or [`Self::release`]
    /// may follow. Pending once the code was handed over.
    pub async fn wait_ended(&mut self) {
        if self.code_taken {
            return std::future::pending().await;
        }
        let Some(session) = self.login.as_mut() else {
            return std::future::pending().await;
        };
        while session.next_frame().await.is_ok() {}
    }

    /// Hands the code to the CLI and waits for its exchange with the service to end. On `Ok` the
    /// login tree is confirmed gone and a credential is in the staging store.
    ///
    /// # Errors
    /// [`SignInError`]. A failed exchange leaves nothing to check; call [`Self::release`].
    pub async fn exchange(&mut self, input: &str) -> Result<(), SignInError> {
        let code = input.trim();
        check_input(code, self.state.as_deref())?;
        let Some(session) = self.login.as_mut() else {
            return Err(SignInError::CliFailed);
        };
        if self.code_taken {
            return Err(InputRejection::StateMismatch.into());
        }
        self.code_taken = true;
        session
            .send_login_code(LoginCodeText::new(code.to_owned()))
            .await
            .map_err(SignInError::Launch)?;
        let ended = tokio::time::timeout(EXCHANGE_DEADLINE, async {
            loop {
                match session.next_frame().await {
                    Ok(BridgeFrame::LoginDone { outcome }) => break Ok(outcome),
                    Ok(_) => {}
                    Err(error) => break Err(error),
                }
            }
        })
        .await;
        let stopped = stop(session).await;
        if !stopped {
            self.unconfirmed = true;
            return Err(SignInError::NotStopped);
        }
        self.permit = session.take_permit();
        match ended {
            Err(_) => Err(SignInError::Timeout),
            Ok(Err(error)) => Err(SignInError::Launch(error)),
            Ok(Ok(LoginOutcome::SignedIn)) => Ok(()),
            Ok(Ok(LoginOutcome::Rejected)) => Err(SignInError::Rejected),
            Ok(Ok(LoginOutcome::Network)) => Err(SignInError::Network),
            Ok(Ok(LoginOutcome::CliFailed)) => Err(SignInError::CliFailed),
        }
    }

    /// Shows the new credential to the service and reports the account it belongs to. The
    /// credential is moved out of the staging store first; it is judged by the rules of a run's
    /// launch (a plan login, Extra Usage off) and bound to no account.
    ///
    /// # Errors
    /// [`SignInError::NoCredential`], [`SignInError::Refused`] with the rule it broke,
    /// [`SignInError::CheckFailed`], [`SignInError::NotStopped`].
    pub async fn check(&mut self) -> Result<Checked, SignInError> {
        let Some(permit) = self.permit.take() else {
            return Err(SignInError::NoCredential);
        };
        let check_dir = self.staging.join("check");
        create_private_dir(&check_dir).map_err(SignInError::Staging)?;
        move_credential(&self.staging.join("cli"), &check_dir)?;
        let (_cancel, cancelled) = tokio::sync::watch::channel(false);
        let mut launch = BridgeConfig::live(
            self.config.bundle.clone(),
            self.staging.join("probe"),
            CHECK_MODEL.to_owned(),
            CHECK_PROMPT.to_owned(),
            Vec::new(),
            self.config.ledger.clone(),
            self.config.profile(check_dir),
        );
        launch.relay_socket = Some(self.relay.socket("p.sock"));
        launch.startup_timeout = CHECK_DEADLINE;
        launch.auxiliary = Some(AuxiliaryLaunch {
            output_schema: None,
            search: false,
            fork_of: None,
            cancel: cancelled,
            deadline: tokio::time::Instant::now() + CHECK_DEADLINE,
        });
        match BridgeSession::start_admitted(launch, permit).await {
            Ok(mut session) => {
                let proof = session.ready().proof.clone();
                let models = model_list(&session.ready().models);
                if !stop(&mut session).await {
                    self.unconfirmed = true;
                    return Err(SignInError::NotStopped);
                }
                let proof = proof.ok_or(SignInError::Refused(AuthRefusal::AccountNotProven))?;
                Ok(Checked {
                    account: AccountId::of_proof(&proof),
                    models,
                })
            }
            Err(BridgeError::Auth(refusal)) => Err(SignInError::Refused(refusal)),
            Err(error) => Err(SignInError::CheckFailed(error)),
        }
    }

    /// The check store: where the credential is after [`Self::check`], and where the managed
    /// profile takes it from.
    pub fn checked_store(&self) -> PathBuf {
        self.staging.join("check")
    }

    /// Keeps what the check proved: the staging area (with the checked credential in it) and
    /// the slot's release pass to the returned [`ProvenSignIn`], which is the one that removes
    /// the area. Nothing of the attempt runs any more. Call it after [`Self::check`] succeeded.
    ///
    /// # Errors
    /// [`SignInError::NotStopped`] when a tree of the attempt could not be confirmed gone (the
    /// area and the slot are then kept, as by [`Self::release`]).
    pub async fn prove(mut self, checked: Checked) -> Result<ProvenSignIn, SignInError> {
        if let Some(session) = self.login.as_mut()
            && !stop(session).await
        {
            self.unconfirmed = true;
        }
        if self.unconfirmed {
            if let Some(permit) = self.permit.take() {
                permit.keep_counted();
            }
            return Err(SignInError::NotStopped);
        }
        Ok(ProvenSignIn {
            staging: self.staging,
            account: checked.account,
            models: checked.models,
        })
    }

    /// Ends the attempt: whatever of it runs is stopped and confirmed, the staging area is
    /// removed and the slot returned. When a tree could not be confirmed gone the area and the
    /// slot are kept (the slot until the core restarts), and so is the error.
    ///
    /// # Errors
    /// [`SignInError::NotStopped`].
    pub async fn release(mut self) -> Result<(), SignInError> {
        if let Some(session) = self.login.as_mut()
            && !stop(session).await
        {
            self.unconfirmed = true;
        }
        if self.unconfirmed {
            if let Some(permit) = self.permit.take() {
                permit.keep_counted();
            }
            return Err(SignInError::NotStopped);
        }
        let _ = std::fs::remove_dir_all(&self.staging);
        Ok(())
    }
}

/// A sign-in the service showed an account for, kept until it is saved or dropped. It holds no
/// process and no slot: only the staging area, which has the checked credential in `check/`.
/// Dropping it, or [`Self::discard`], removes the area.
#[derive(Debug)]
pub struct ProvenSignIn {
    staging: PathBuf,
    account: AccountId,
    models: Vec<String>,
}

impl ProvenSignIn {
    /// The account the service showed.
    pub fn account(&self) -> &AccountId {
        &self.account
    }

    /// The model ids the CLI offered in the check launch: at most [`MAX_MODELS`], each a Claude
    /// id in a closed alphabet, without repeats.
    pub fn models(&self) -> &[String] {
        &self.models
    }

    /// Whether this sign-in could become `profile`'s now (see [`ManagedProfile::precheck`]).
    ///
    /// # Errors
    /// [`CommitError`]; nothing is written.
    pub fn precheck(&self, profile: &ManagedProfile) -> Result<(), CommitError> {
        profile.precheck(&self.account)
    }

    /// Makes this sign-in `profile`'s ([`ManagedProfile::commit`]) and removes the staging area,
    /// whether or not that worked. The caller holds the settings writer's lock.
    ///
    /// # Errors
    /// [`CommitError`]; the profile is then in a state its readiness reads honestly.
    pub fn commit_into(self, profile: &ManagedProfile) -> Result<(), CommitError> {
        profile.commit(&self.account, &self.staging.join("check"))
    }

    /// Removes the staging area now (what dropping does, with the outcome). Idempotent. The area
    /// is removed through descriptors; one below a link, or of a name that is not the host's own
    /// shape, is refused and left.
    ///
    /// # Errors
    /// The I/O error of the removal; an area that is already gone is not an error.
    pub fn discard(self) -> std::io::Result<()> {
        remove_staging(&self.staging)
    }
}

impl Drop for ProvenSignIn {
    fn drop(&mut self) {
        let _ = remove_staging(&self.staging);
    }
}

/// The most models a sign-in reports.
pub const MAX_MODELS: usize = 64;

/// The ids `ready` reported, held to the bridge's own rule again (the host does not take the
/// bridge's word): a Claude id in a closed alphabet of at most 128 bytes, each once, and no more
/// than [`MAX_MODELS`].
fn model_list(reported: &[String]) -> Vec<String> {
    let fine = |id: &str| {
        id.len() <= 128
            && id.starts_with("claude-")
            && id.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'_' | b':' | b'[' | b']' | b'-')
            })
    };
    let mut list: Vec<String> = Vec::new();
    for id in reported.iter().take(MAX_MODELS) {
        if fine(id) && !list.contains(id) {
            list.push(id.clone());
        }
    }
    list
}

/// Removes a staging area: the directory is entered by descriptor from its parent, which is
/// opened without a link anywhere on its path.
fn remove_staging(staging: &Path) -> std::io::Result<()> {
    let (Some(parent), Some(name)) = (staging.parent(), staging.file_name()) else {
        return Err(std::io::Error::other("not a staging area"));
    };
    if !name
        .to_str()
        .is_some_and(|name| is_host_name(name, STAGING_PREFIX))
    {
        return Err(std::io::Error::other("not a staging area"));
    }
    let parent = match sandbox::pinned::open_absolute_directory(parent) {
        Ok(parent) => parent.fd,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    remove_tree(&parent, name, 0)
}

/// The login or check tree: stopped and observed gone. `false` keeps its count for good.
async fn stop(session: &mut BridgeSession) -> bool {
    let retired = session.retire().await.is_ok();
    if retired && !stop_unconfirmed_for_tests() {
        return true;
    }
    session.keep_counted();
    false
}

/// Makes the next `stop` of this thread report its tree as not confirmed gone, though it was
/// stopped (a test of what the host does with an unconfirmed tree needs no real one). Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_next_stop_for_tests() {
    UNCONFIRMED_STOP.with(|armed| armed.set(true));
}

#[cfg(feature = "live-test-endpoints")]
thread_local! {
    static UNCONFIRMED_STOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(feature = "live-test-endpoints")]
fn stop_unconfirmed_for_tests() -> bool {
    UNCONFIRMED_STOP.with(|armed| armed.replace(false))
}

#[cfg(not(feature = "live-test-endpoints"))]
const fn stop_unconfirmed_for_tests() -> bool {
    false
}

fn random_hex() -> Result<String, SignInError> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes)
        .map_err(|error| SignInError::Staging(std::io::Error::other(error.to_string())))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The `state` of the authorization URL the CLI printed (the bridge already held it to the
/// official page and the fixed redirect).
fn state_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .query_pairs()
        .find_map(|(key, value)| (key == "state").then(|| value.into_owned()))
        .filter(|state| !state.is_empty())
}

/// What the page URL tells about the attempt, for the two shapes the bridge lets through:
/// `Some(Some(state))` for the first (`claude.com/cai/oauth/authorize?...&state=...`),
/// `Some(None)` for the second (`claude.ai/oauth/authorize?<one opaque token>`, no state in the
/// URL: the host cannot pre-check the pasted code, the CLI still verifies it), `None` for
/// anything else (user decision question-f1be97248255cada769c9d39432d5a70-0).
fn page_state(url: &str) -> Option<Option<String>> {
    if let Some(state) = state_of(url) {
        return Some(Some(state));
    }
    is_opaque_page(url).then_some(None)
}

/// The second shape, exactly: https, `claude.ai`, no port, user or fragment, path
/// `/oauth/authorize`, and a query that is one token of `[A-Za-z0-9_-]{16,128}`.
fn is_opaque_page(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let token = url.query().unwrap_or_default();
    url.scheme() == "https"
        && url.host_str() == Some("claude.ai")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
        && url.path() == "/oauth/authorize"
        && (16..=128).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn check_input(code: &str, state: Option<&str>) -> Result<(), InputRejection> {
    let Some((head, tail)) = code.split_once('#') else {
        return Err(InputRejection::Malformed);
    };
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| (0x21..=0x7e).contains(&byte) && byte != b'#')
    };
    if !plain(head) || !plain(tail) || code.len() > 2048 {
        return Err(InputRejection::Malformed);
    }
    match state {
        Some(state) if tail != state => Err(InputRejection::StateMismatch),
        _ => Ok(()),
    }
}

/// Moves the credential file the CLI wrote into `check`, by descriptor: the one object the CLI
/// made is renamed, whatever else the staging store holds stays behind.
fn move_credential(from: &Path, to: &Path) -> Result<(), SignInError> {
    let open = |path: &Path| {
        sandbox::pinned::open_absolute_directory(path)
            .map(|dir| dir.fd)
            .map_err(SignInError::Staging)
    };
    let (from_fd, to_fd) = (open(from)?, open(to)?);
    let name = OsStr::new(CREDENTIALS);
    match sandbox::pinned::stat_child_meta(&from_fd, name) {
        Ok(meta) if meta.kind == sandbox::pinned::ChildKind::File => {}
        Ok(_) | Err(_) => return Err(SignInError::NoCredential),
    }
    rustix::fs::renameat(&from_fd, name, &to_fd, name)
        .map_err(|error| SignInError::Staging(std::io::Error::from(error)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = "abcdefghijklmnopqrstuvwxyz012345";

    // Given: the input shapes a person can paste
    // When: they are checked against this attempt's state
    // Then: only `<code>#<state>` of this attempt passes; a code of another attempt, a missing
    //       half, whitespace inside and a second `#` never reach the CLI
    #[test]
    fn only_a_code_of_this_attempt_goes_to_the_cli() {
        assert_eq!(check_input(&format!("c0de#{STATE}"), Some(STATE)), Ok(()));
        assert_eq!(
            check_input("c0de#another-state", Some(STATE)),
            Err(InputRejection::StateMismatch)
        );
        for malformed in [
            "",
            "c0de",
            "#",
            "c0de#",
            "#state",
            "a b#c",
            "a#b#c",
            "a\u{7f}#b",
        ] {
            assert_eq!(
                check_input(malformed, Some(STATE)),
                Err(InputRejection::Malformed),
                "{malformed:?}"
            );
        }
    }

    // Given: an attempt whose page URL carried no state (the second shape)
    // When: inputs are checked
    // Then: the shape is still checked here, and no state is compared (the CLI verifies it)
    #[test]
    fn an_attempt_without_a_page_state_checks_only_the_shape_of_the_input() {
        assert_eq!(check_input("c0de#anything", None), Ok(()));
        for malformed in ["", "c0de", "#", "c0de#", "#state", "a b#c", "a#b#c"] {
            assert_eq!(
                check_input(malformed, None),
                Err(InputRejection::Malformed),
                "{malformed:?}"
            );
        }
    }

    // Given: the page URLs the bridge can pass on
    // When: the host reads what they say about the attempt
    // Then: the first shape gives its state, the second exactly one opaque token on claude.ai
    //       with none, and everything else (also the first shape without a state, and either
    //       shape on the other's host or path) is no login page
    #[test]
    fn the_page_is_one_of_two_shapes_and_the_second_has_no_state() {
        let token = "z-mmBeI_sVrrHvAbCdEfGhIjKlMnOpQrStUvWx012345";
        assert_eq!(
            page_state(&format!(
                "https://claude.com/cai/oauth/authorize?code=true&state={STATE}"
            )),
            Some(Some(STATE.to_owned()))
        );
        assert_eq!(
            page_state(&format!("https://claude.ai/oauth/authorize?{token}")),
            Some(None)
        );
        let refused = [
            "https://claude.com/cai/oauth/authorize?code=true".to_owned(),
            "http://claude.ai/oauth/authorize?z-mmBeI_sVrrHvAbCdEfGhIjKl".to_owned(),
            format!("https://claude.com/oauth/authorize?{token}"),
            format!("https://claude.ai/cai/oauth/authorize?{token}"),
            format!("https://claude.ai.evil.example/oauth/authorize?{token}"),
            format!("https://user@claude.ai/oauth/authorize?{token}"),
            format!("https://claude.ai:8443/oauth/authorize?{token}"),
            format!("https://claude.ai/oauth/authorize?{token}#fragment"),
            format!("https://claude.ai/oauth/authorize?{token}&x=1"),
            format!("https://claude.ai/oauth/authorize?x={token}"),
            "https://claude.ai/oauth/authorize?short".to_owned(),
            format!("https://claude.ai/oauth/authorize?{}", "a".repeat(129)),
            "https://claude.ai/oauth/authorize".to_owned(),
            "not a url".to_owned(),
        ];
        for url in refused {
            assert_eq!(page_state(&url), None, "{url}");
        }
    }

    // Given: the URL the bridge passes on
    // When: its state is read
    // Then: it is the `state` parameter, and a URL without one has none
    #[test]
    fn the_state_is_read_from_the_page_url() {
        let url = format!("https://claude.com/cai/oauth/authorize?code=true&state={STATE}&x=1");
        assert_eq!(state_of(&url).as_deref(), Some(STATE));
        assert_eq!(
            state_of("https://claude.com/cai/oauth/authorize?code=true"),
            None
        );
        assert_eq!(state_of("not a url"), None);
    }
}
