//! The Claude Agent SDK sign-in of the `auth` area (ADR 0048, sign-in).
//!
//! The pinned Claude Code's own `auth login --claudeai` runs in the inference sandbox
//! ([`providers::provider::claude_agent_sdk::SignInAttempt`]); this module is the host side of it:
//! what a sign-in is for ([`SdkTarget`]), how the area's login machinery drives it
//! ([`ClaudeSdkFlow`]) and how it ends:
//!
//! - for a saved provider it is made permanent at once, under the settings writer lock, after the
//!   provider is read again from the file (it must still be the same Claude subscription provider
//!   that signs in from here);
//! - for a provider of an Add form it is held ([`super::draft_sign_ins::DraftSignIns`]) until the
//!   provider is saved.
//!
//! No keychain is read or written. The pasted code goes to the sign-in and nowhere else; what the
//! failures say is the closed set of [`LoginFailure`].

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use providers::provider::claude_agent_sdk::{
    AuthRefusal, CommitError, InputCheck, InputRejection, ManagedProfile, ProvenSignIn, Readiness,
    SignInAttempt, SignInConfig, SignInError, managed_bundle, managed_root, open_pinned_bundle,
};
use sandbox::SpawnLedger;
use workbench_protocol::{
    ids::OperationId,
    namespaces::auth::{LoginInputRejection, LoginMethod, SdkProblem},
};

use super::{
    BoxFuture, Callback, LoginFailure, LoginFlow, SdkTarget,
    draft_sign_ins::{DraftSignIns, HeldSignIn, KeepRefusal},
};

/// What the sign-in shares with the `settings` area: the writer lock a permanent sign-in is made
/// under, and where a draft is kept.
pub(crate) struct Shared {
    pub(crate) writer: Arc<tokio::sync::Mutex<()>>,
    pub(crate) drafts: Arc<DraftSignIns>,
}

/// What a test does to the sign-in's configuration before it is used (send it to a stand-in).
pub type AdjustSignIn = Arc<dyn Fn(SignInConfig) -> SignInConfig + Send + Sync>;

/// The Claude Agent SDK sign-in of one core.
pub struct ClaudeSdk {
    config_dir: PathBuf,
    ledger: SpawnLedger,
    adjust: Option<AdjustSignIn>,
    shared: std::sync::OnceLock<Arc<Shared>>,
}

impl ClaudeSdk {
    /// The product's sign-in below `config_dir`.
    pub fn product(config_dir: PathBuf, ledger: SpawnLedger) -> Arc<Self> {
        Arc::new(Self {
            config_dir,
            ledger,
            adjust: None,
            shared: std::sync::OnceLock::new(),
        })
    }

    /// As [`Self::product`], with `adjust` applied to every sign-in's configuration. For tests
    /// that send the sign-in to a stand-in of the official hosts.
    pub fn product_adjusted(
        config_dir: PathBuf,
        ledger: SpawnLedger,
        adjust: AdjustSignIn,
    ) -> Arc<Self> {
        Arc::new(Self {
            config_dir,
            ledger,
            adjust: Some(adjust),
            shared: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn bind(&self, shared: Arc<Shared>) {
        let _ = self.shared.set(shared);
    }

    /// Drops the sign-in `login_id` made for a provider that is not saved, whether it is kept
    /// already or is still being finished.
    pub fn discard_draft(&self, login_id: &OperationId) {
        if let Some(shared) = self.shared.get() {
            shared.drafts.discard(login_id);
        }
    }

    /// Why this core cannot sign in at all, from what is known at build time.
    pub fn static_problem(&self) -> Option<SdkProblem> {
        let wired = cfg!(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "macos", target_arch = "aarch64")
        ));
        if !(wired && providers::provider::claude_agent_sdk::PLATFORM_ENABLED) {
            return Some(SdkProblem::UnsupportedPlatform);
        }
        managed_bundle()
            .is_none()
            .then_some(SdkProblem::NoBundledClaudeCode)
    }

    /// What the saved sign-in of the managed provider `name` says now, read from its directory.
    pub fn readiness(&self, name: &str) -> Readiness {
        ManagedProfile::locate(&self.config_dir, name).readiness(None)
    }

    /// Why `name` cannot sign in from here: the build, or the saved record.
    pub fn problem_of(&self, name: &str) -> Option<SdkProblem> {
        self.static_problem().or(match self.readiness(name) {
            Readiness::BindingLost => Some(SdkProblem::BindingLost),
            Readiness::RecordUnreadable => Some(SdkProblem::RecordUnreadable),
            Readiness::Ready(_) | Readiness::SignInRequired { .. } => None,
        })
    }

    /// The sign-in's configuration: the caller's, or the product's (the bundle this build carries,
    /// opened off the async threads: opening it checks its files).
    async fn sign_in_config(&self) -> Result<SignInConfig, LoginFailure> {
        let (config_dir, ledger, adjust) = (
            self.config_dir.clone(),
            self.ledger.clone(),
            self.adjust.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let path = managed_bundle().ok_or(LoginFailure::ClaudeNoBundle)?;
            let bundle =
                open_pinned_bundle(&path).map_err(|_| LoginFailure::ClaudeCouldNotStart)?;
            let config = SignInConfig::new(bundle, managed_root(&config_dir), ledger);
            Ok(match adjust {
                Some(adjust) => adjust(config),
                None => config,
            })
        })
        .await
        .map_err(|_| LoginFailure::ClaudeCouldNotStart)?
    }

    /// Prepares the sign-in of `target`: the login launched, its page known, the code awaited.
    pub async fn begin(
        &self,
        login_id: OperationId,
        target: SdkTarget,
    ) -> Result<Arc<dyn LoginFlow>, LoginFailure> {
        if let Some(problem) = self.static_problem() {
            return Err(match problem {
                SdkProblem::UnsupportedPlatform => LoginFailure::ClaudeUnsupportedSystem,
                _ => LoginFailure::ClaudeNoBundle,
            });
        }
        let Some(shared) = self.shared.get().cloned() else {
            return Err(LoginFailure::Unavailable);
        };
        if let SdkTarget::Saved { profile } = &target {
            match self.readiness(profile) {
                Readiness::BindingLost => return Err(LoginFailure::ClaudeOtherAccount),
                Readiness::RecordUnreadable => return Err(LoginFailure::ClaudeRecordUnreadable),
                Readiness::Ready(_) | Readiness::SignInRequired { .. } => {}
            }
        }
        let config = self.sign_in_config().await?;
        let attempt = SignInAttempt::begin(config)
            .await
            .map_err(|error| failure_of(&error))?;
        Ok(Arc::new(ClaudeSdkFlow {
            url: attempt.url().to_owned(),
            check: attempt.input_check(),
            attempt: tokio::sync::Mutex::new(Some(attempt)),
            accepted: AtomicBool::new(false),
            login_id,
            target,
            config_dir: self.config_dir.clone(),
            shared,
        }))
    }
}

/// What a sign-in's error says to a person.
fn failure_of(error: &SignInError) -> LoginFailure {
    match error {
        SignInError::Busy => LoginFailure::ClaudeBusy,
        SignInError::NeedsRestart | SignInError::NotStopped => LoginFailure::ClaudeNeedsRestart,
        SignInError::Input(_) | SignInError::Rejected => LoginFailure::ClaudeCodeRejected,
        SignInError::Network => LoginFailure::ClaudeUnreachable,
        SignInError::Refused(refusal) => match refusal {
            AuthRefusal::ExtraUsageNotExcluded => LoginFailure::ClaudeExtraUsage,
            AuthRefusal::NotPlanLogin(_) => LoginFailure::ClaudeNoPlan,
            _ => LoginFailure::ClaudeCouldNotStart,
        },
        SignInError::Staging(_)
        | SignInError::Launch(_)
        | SignInError::NoLoginPage
        | SignInError::CliFailed
        | SignInError::Timeout
        | SignInError::NoCredential
        | SignInError::CheckFailed(_) => LoginFailure::ClaudeCouldNotStart,
    }
}

/// A sign-in being made, driven by the area's login machinery.
struct ClaudeSdkFlow {
    url: String,
    check: InputCheck,
    /// Held across the wait for the code (which only the end of the login tree interrupts) and
    /// taken, not held, by the exchange: the wait is dropped before the exchange starts.
    attempt: tokio::sync::Mutex<Option<SignInAttempt>>,
    /// A pasted input was accepted: the exchange is the login's now, not the wait's release.
    accepted: AtomicBool,
    login_id: OperationId,
    target: SdkTarget,
    config_dir: PathBuf,
    shared: Arc<Shared>,
}

impl ClaudeSdkFlow {
    async fn give_back(&self) {
        let attempt = self.attempt.lock().await.take();
        if let Some(attempt) = attempt {
            let _ = attempt.release().await;
        }
    }

    /// Makes `proven` the sign-in of the saved provider it was made for, once the provider is
    /// read again and still is one that signs in from here.
    async fn keep_for_saved(&self, name: &str, proven: ProvenSignIn) -> Result<(), LoginFailure> {
        let _writer = self.shared.writer.lock().await;
        let (dir, profile_name) = (self.config_dir.clone(), name.to_owned());
        tokio::task::spawn_blocking(move || {
            let saved = super::load_profiles(&dir)
                .map_err(|_| LoginFailure::ClaudeProviderChanged)?
                .into_iter()
                .find(|profile| profile.name == profile_name)
                .ok_or(LoginFailure::ClaudeProviderChanged)?;
            if saved.sdk != Some(super::SdkClass::Managed) {
                return Err(LoginFailure::ClaudeProviderChanged);
            }
            let managed = ManagedProfile::locate(&dir, &profile_name);
            if let Err(error) = proven.precheck(&managed) {
                return Err(refusal_of(&error));
            }
            proven
                .commit_into(&managed)
                .map_err(|error| refusal_of(&error))
        })
        .await
        .map_err(|_| LoginFailure::ClaudeNotSaved)?
    }
}

fn refusal_of(error: &CommitError) -> LoginFailure {
    match error {
        CommitError::DifferentAccount => LoginFailure::ClaudeOtherAccount,
        CommitError::Unbound(_) => LoginFailure::ClaudeRecordUnreadable,
        CommitError::Io(_) => LoginFailure::ClaudeNotSaved,
    }
}

impl LoginFlow for ClaudeSdkFlow {
    fn authorize_url(&self) -> String {
        self.url.clone()
    }

    fn accepts_input(&self) -> bool {
        true
    }

    fn check_input(&self, input: &str) -> Result<Callback, LoginInputRejection> {
        match self.check.check(input) {
            Ok(()) => {
                self.accepted.store(true, Ordering::SeqCst);
                Ok(Callback::new(input.trim()))
            }
            Err(InputRejection::Malformed) => Err(LoginInputRejection::Malformed),
            Err(InputRejection::StateMismatch) => Err(LoginInputRejection::StateMismatch),
        }
    }

    fn wait_loopback(
        &self,
        _stop: Arc<AtomicBool>,
    ) -> BoxFuture<'_, Result<Callback, LoginFailure>> {
        Box::pin(async move {
            let mut held = self.attempt.lock().await;
            let Some(attempt) = held.as_mut() else {
                return std::future::pending().await;
            };
            attempt.wait_ended().await;
            Err(LoginFailure::ClaudeCouldNotStart)
        })
    }

    fn complete(&self, callback: Callback) -> BoxFuture<'_, Result<Option<u64>, LoginFailure>> {
        Box::pin(async move {
            let Some(mut attempt) = self.attempt.lock().await.take() else {
                return Err(LoginFailure::Unavailable);
            };
            let checked = async {
                attempt.exchange(callback.expose()).await?;
                attempt.check().await
            }
            .await;
            let checked = match checked {
                Ok(checked) => checked,
                Err(error) => {
                    let _ = attempt.release().await;
                    return Err(failure_of(&error));
                }
            };
            let proven = attempt
                .prove(checked)
                .await
                .map_err(|error| failure_of(&error))?;
            match &self.target {
                SdkTarget::Saved { profile } => {
                    self.keep_for_saved(profile, proven).await?;
                }
                SdkTarget::Draft => {
                    let held = HeldSdk {
                        proven,
                        config_dir: self.config_dir.clone(),
                    };
                    self.shared
                        .drafts
                        .hold(self.login_id.clone(), Box::new(held));
                }
            }
            Ok(None)
        })
    }

    fn release(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if !self.accepted.load(Ordering::SeqCst) {
                self.give_back().await;
            }
        })
    }

    fn end(&self) -> BoxFuture<'_, ()> {
        Box::pin(self.give_back())
    }
}

/// A sign-in of an Add form that is not saved yet.
struct HeldSdk {
    proven: ProvenSignIn,
    config_dir: PathBuf,
}

impl HeldSignIn for HeldSdk {
    fn method(&self) -> LoginMethod {
        LoginMethod::ClaudeAgentSdk
    }

    fn models(&self) -> &[String] {
        self.proven.models()
    }

    fn precheck(&self, name: &str) -> Result<(), KeepRefusal> {
        self.proven
            .precheck(&ManagedProfile::locate(&self.config_dir, name))
            .map_err(keep_refusal)
    }

    fn commit(self: Box<Self>, name: &str) -> Result<(), KeepRefusal> {
        let Self { proven, config_dir } = *self;
        proven
            .commit_into(&ManagedProfile::locate(&config_dir, name))
            .map_err(keep_refusal)
    }
}

fn keep_refusal(error: CommitError) -> KeepRefusal {
    match error {
        CommitError::DifferentAccount => KeepRefusal::OtherAccount,
        CommitError::Unbound(_) => KeepRefusal::Unusable,
        CommitError::Io(_) => KeepRefusal::Failed,
    }
}
