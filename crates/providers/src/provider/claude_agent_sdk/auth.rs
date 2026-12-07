//! The live launch: a dedicated, officially signed-in profile and the official destinations
//! (ADR 0048, decision 4; stage 1C). It is a different launch configuration from the offline
//! one (dummy credential, loopback mock) and the two are never mixed: [`AuthLaunch`] is exactly
//! one of them.
//!
//! What the pinned Claude Code 2.1.329 reads and writes for authentication (offline analysis
//! of the binary and the run of the launcher against a synthetic profile, see
//! `sidecars/claude-agent-sdk/GATE.md`, "1C"):
//!
//! - `<store>/.credentials.json`, opened `O_NOFOLLOW` and written back atomically with mode
//!   0600 when the access token is refreshed. `<store>` is `CLAUDE_SECURESTORAGE_CONFIG_DIR`,
//!   else `CLAUDE_CONFIG_DIR`. The launcher sets the first, so the credential store is a mount
//!   of its own, apart from the run's transcript directory. The store holds nothing else but
//!   the lock below: the launcher refuses a profile directory with any other content.
//! - `<store>/.oauth_refresh.lock`, a lock directory (stale after 60 s, touched every 5 s) taken
//!   around a refresh. It lives in the shared profile directory, so two sessions of one profile
//!   exclude each other there, whatever their PID namespaces.
//! - `<config>/.claude.json` (`oauthAccount`): the account the CLI works as. **The launcher
//!   writes nothing into it.** It removes the run's old copy, so that the CLI has no local
//!   account record and fetches `GET /api/oauth/profile` with the credential it is about to
//!   use; what the service answers for that bearer (account and organisation UUIDs, whether
//!   Extra Usage is enabled) is the CLI's own record, which the bridge reports as the proof.
//! - A refresh posts the refresh token to `https://platform.claude.com/v1/oauth/token` (JSON,
//!   `grant_type=refresh_token`); inference and profile lookups go to `api.anthropic.com`.
//!   Those two `host:443` pairs are the only destinations the relay allows.

use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::protocol::{AccountProof, AccountReport};

const CREDENTIALS_FILE: &str = ".credentials.json";
const REFRESH_LOCK: &str = ".oauth_refresh.lock";
const RUN_ACCOUNT_FILE: &str = ".claude.json";

/// The plan names the CLI reports for a subscription login. Anything else (an API-key label,
/// an environment token, a name this build does not know) is not a plan login.
const PLAN_SUBSCRIPTIONS: [&str; 4] = [
    "Claude Pro",
    "Claude Max",
    "Claude Team",
    "Claude Enterprise",
];

/// Why a profile cannot be used. No value of the profile appears here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProfileProblem {
    #[error("the profile directory is missing or is not a plain directory")]
    DirectoryMissing,
    #[error("the profile directory is readable by others or owned by someone else")]
    DirectoryNotPrivate,
    #[error("a directory above the profile can be replaced by someone else")]
    UntrustedAncestor,
    #[error("the profile directory holds something besides the credential file and its lock")]
    ForeignContent,
    #[error("the profile directory holds no credential file")]
    CredentialsMissing,
    #[error("the credential file is not a private regular file of this user")]
    CredentialsNotPrivate,
    #[error("the profile overlaps the run's own directories")]
    OverlapsRun,
    #[error("the run's old account record cannot be removed")]
    RunRecordNotRemovable,
}

/// What kind of sign-in the CLI reported when it is not a plan login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    /// The CLI reports no sign-in it can use: none was made, or a refresh no longer works.
    NoUsableLogin,
    EnvironmentToken,
    ApiKey,
    OtherProvider,
    /// A source this build does not know.
    OtherSource,
    UnknownPlan,
}

/// The typed reasons a live launch is refused before anything is sent. The run that asked is
/// stopped; no other run is touched. Nothing here carries a credential, an account value or
/// the child's own text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum AuthRefusal {
    #[error("the dedicated profile cannot be used: {0}")]
    Profile(ProfileProblem),
    #[error("the CLI reported no account, so none can be matched")]
    AccountNotReported,
    #[error("the sign-in is not a plan login")]
    NotPlanLogin(AuthKind),
    #[error("the service has not shown which account the credential belongs to")]
    AccountNotProven,
    #[error("the credential belongs to a different account than the run is bound to")]
    AccountMismatch,
    #[error("Extra Usage (paid overflow) is not shown to be off for the account")]
    ExtraUsageNotExcluded,
    #[error("the credential store that is mounted is not the one that was checked")]
    StoreChanged,
}

/// A non-secret identifier of an account: a digest of the account and organisation UUIDs the
/// service returned for the credential. It names the account, not the profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountId(String);

impl AccountId {
    pub fn of_uuids(account_uuid: &str, organization_uuid: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(account_uuid.trim().to_lowercase().as_bytes());
        hasher.update([0]);
        hasher.update(organization_uuid.trim().to_lowercase().as_bytes());
        let hex: String = hasher
            .finalize()
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(format!("acct-{hex}"))
    }

    pub fn of_proof(proof: &AccountProof) -> Self {
        Self::of_uuids(&proof.account_uuid, &proof.organization_uuid)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Which destinations a live launch reaches.
#[derive(Clone)]
pub(super) enum Endpoints {
    /// The official hosts, resolved by the host and refused unless globally routable, with the
    /// CLI verifying TLS and hostnames against the public roots. No CA file is passed on.
    Official,
    /// A loopback TLS stand-in for the official hosts, for tests only. This variant does not
    /// exist in a build without the `live-test-endpoints` feature and no configuration can
    /// name it.
    #[cfg(feature = "live-test-endpoints")]
    Redirected(super::session::LoopbackUpstream),
}

/// The identity of the credential store directory that was checked: the bridge looks at what
/// is actually mounted in the sandbox and refuses a different object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoreIdentity {
    pub dev: u64,
    pub ino: u64,
}

/// A dedicated profile the launch signs in with, and the account the run is bound to.
#[derive(Clone)]
pub struct LiveProfile {
    dir: PathBuf,
    expected: AccountId,
    pub(super) endpoints: Endpoints,
}

impl LiveProfile {
    /// `dir` is the credential store of the dedicated profile: a directory that holds the
    /// credential file and nothing else; `expected` the account the run is bound to: the
    /// saved binding on a resume, the account the user chose for a new run.
    pub fn new(dir: PathBuf, expected: AccountId) -> Self {
        Self {
            dir,
            expected,
            endpoints: Endpoints::Official,
        }
    }

    /// Sends the launch to a loopback stand-in of the official hosts. Tests only.
    #[cfg(feature = "live-test-endpoints")]
    #[must_use]
    pub fn redirected_to(mut self, upstream: super::session::LoopbackUpstream) -> Self {
        self.endpoints = Endpoints::Redirected(upstream);
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Checks the profile on disk and removes the run's old account record. Reads no credential:
    /// only that the credential file exists and is private, and that the directory is the
    /// kind of place the credential may live in. Returns the identity of the checked store.
    ///
    /// # Errors
    /// [`AuthRefusal::Profile`] with the problem found.
    pub(super) fn prepare(&self, run_config_dir: &Path) -> Result<StoreIdentity, AuthRefusal> {
        let refuse = AuthRefusal::Profile;
        let dir_meta = std::fs::symlink_metadata(&self.dir)
            .ok()
            .filter(std::fs::Metadata::is_dir)
            .ok_or(refuse(ProfileProblem::DirectoryMissing))?;
        let run_owner = std::fs::metadata(run_config_dir)
            .map_err(|_| refuse(ProfileProblem::OverlapsRun))?
            .uid();
        if dir_meta.permissions().mode() & 0o077 != 0 || dir_meta.uid() != run_owner {
            return Err(refuse(ProfileProblem::DirectoryNotPrivate));
        }
        let real = std::fs::canonicalize(&self.dir)
            .map_err(|_| refuse(ProfileProblem::DirectoryMissing))?;
        let run = std::fs::canonicalize(run_config_dir)
            .map_err(|_| refuse(ProfileProblem::OverlapsRun))?;
        if real.starts_with(&run) || run.starts_with(&real) {
            return Err(refuse(ProfileProblem::OverlapsRun));
        }
        for ancestor in real.ancestors().skip(1) {
            let meta = std::fs::symlink_metadata(ancestor)
                .map_err(|_| refuse(ProfileProblem::UntrustedAncestor))?;
            let mode = meta.permissions().mode();
            let ours = meta.uid() == run_owner || meta.uid() == 0;
            let replaceable = mode & 0o022 != 0 && mode & 0o1000 == 0;
            if !meta.is_dir() || !ours || replaceable {
                return Err(refuse(ProfileProblem::UntrustedAncestor));
            }
        }
        let entries =
            std::fs::read_dir(&real).map_err(|_| refuse(ProfileProblem::DirectoryMissing))?;
        for entry in entries {
            let entry = entry.map_err(|_| refuse(ProfileProblem::DirectoryMissing))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let known = name == CREDENTIALS_FILE
                || name == REFRESH_LOCK
                || name.starts_with(&format!("{CREDENTIALS_FILE}."));
            if !known {
                return Err(refuse(ProfileProblem::ForeignContent));
            }
        }
        let credentials = std::fs::symlink_metadata(real.join(CREDENTIALS_FILE))
            .map_err(|_| refuse(ProfileProblem::CredentialsMissing))?;
        if !credentials.is_file()
            || credentials.permissions().mode() & 0o077 != 0
            || credentials.uid() != run_owner
        {
            return Err(refuse(ProfileProblem::CredentialsNotPrivate));
        }
        match std::fs::remove_file(run_config_dir.join(RUN_ACCOUNT_FILE)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(refuse(ProfileProblem::RunRecordNotRemovable)),
        }
        Ok(StoreIdentity {
            dev: dir_meta.dev(),
            ino: dir_meta.ino(),
        })
    }

    /// Matches what the CLI reports and the service has shown about the credential against the
    /// plan-login rule, the run's binding and the Extra Usage rule. This runs before the first
    /// input of the session is handed over. The account is the one the **service** returned for
    /// the bearer the session will send (`proof`), never what a local file displays.
    ///
    /// # Errors
    /// The refusal that applies; anything that cannot be classified is refused, never accepted.
    pub(super) fn verify(
        &self,
        report: &AccountReport,
        proof: Option<&AccountProof>,
    ) -> Result<AccountId, AuthRefusal> {
        classify(report)?;
        let proof = proof.ok_or(AuthRefusal::AccountNotProven)?;
        let actual = AccountId::of_proof(proof);
        if actual != self.expected {
            return Err(AuthRefusal::AccountMismatch);
        }
        if proof.has_extra_usage_enabled != Some(false) {
            return Err(AuthRefusal::ExtraUsageNotExcluded);
        }
        Ok(actual)
    }
}

/// The closed rule for a plan login: a subscription label from the known set, no environment
/// token, no API key, the first-party provider. Everything else names why it is not.
fn classify(report: &AccountReport) -> Result<(), AuthRefusal> {
    let blank = |value: &Option<String>| value.as_deref().is_none_or(|v| v.trim().is_empty());
    match report.token_source.as_deref().map(str::trim) {
        None | Some("") => {}
        Some("none") => return Err(AuthRefusal::NotPlanLogin(AuthKind::NoUsableLogin)),
        Some(source)
            if source.starts_with("CLAUDE_CODE_OAUTH_TOKEN") || source.starts_with("CCR_") =>
        {
            return Err(AuthRefusal::NotPlanLogin(AuthKind::EnvironmentToken));
        }
        Some(_) => return Err(AuthRefusal::NotPlanLogin(AuthKind::OtherSource)),
    }
    if !blank(&report.api_key_source) {
        return Err(AuthRefusal::NotPlanLogin(AuthKind::ApiKey));
    }
    if !blank(&report.api_provider) && report.api_provider.as_deref() != Some("firstParty") {
        return Err(AuthRefusal::NotPlanLogin(AuthKind::OtherProvider));
    }
    match report.subscription_type.as_deref().map(str::trim) {
        Some(plan) if PLAN_SUBSCRIPTIONS.contains(&plan) => Ok(()),
        Some(plan) if !plan.is_empty() => Err(AuthRefusal::NotPlanLogin(AuthKind::UnknownPlan)),
        _ => Err(AuthRefusal::AccountNotReported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(subscription: Option<&str>) -> AccountReport {
        AccountReport {
            subscription_type: subscription.map(str::to_owned),
            ..AccountReport::default()
        }
    }

    fn proof(account: &str, organization: &str, extra: Option<bool>) -> AccountProof {
        AccountProof {
            account_uuid: account.to_owned(),
            organization_uuid: organization.to_owned(),
            has_extra_usage_enabled: extra,
            billing_type: None,
            fetched_at_ms: 1,
        }
    }

    // Given: the reports a plan login, an API key, an environment token, another provider
    //        and a label this build does not know produce
    // When: they are classified
    // Then: only the known plan labels pass; each other shape is refused with its kind
    #[test]
    fn only_a_known_plan_label_without_a_token_or_key_is_a_plan_login() {
        for plan in PLAN_SUBSCRIPTIONS {
            assert_eq!(classify(&report(Some(plan))), Ok(()));
        }
        let with = |edit: fn(&mut AccountReport)| {
            let mut r = report(Some("Claude Max"));
            edit(&mut r);
            classify(&r)
        };
        assert_eq!(
            with(|r| r.token_source = Some("CLAUDE_CODE_OAUTH_TOKEN".into())),
            Err(AuthRefusal::NotPlanLogin(AuthKind::EnvironmentToken))
        );
        assert_eq!(
            with(|r| r.token_source = Some("none".into())),
            Err(AuthRefusal::NotPlanLogin(AuthKind::NoUsableLogin))
        );
        assert_eq!(
            with(|r| r.token_source = Some("somewhere-else".into())),
            Err(AuthRefusal::NotPlanLogin(AuthKind::OtherSource))
        );
        assert_eq!(
            with(|r| r.api_key_source = Some("ANTHROPIC_API_KEY".into())),
            Err(AuthRefusal::NotPlanLogin(AuthKind::ApiKey))
        );
        assert_eq!(
            with(|r| r.api_provider = Some("bedrock".into())),
            Err(AuthRefusal::NotPlanLogin(AuthKind::OtherProvider))
        );
        assert_eq!(
            with(|r| r.subscription_type = Some("Claude API".into())),
            Err(AuthRefusal::NotPlanLogin(AuthKind::UnknownPlan))
        );
        assert_eq!(
            with(|r| r.subscription_type = Some("  ".into())),
            Err(AuthRefusal::AccountNotReported)
        );
        assert_eq!(
            with(|r| r.subscription_type = None),
            Err(AuthRefusal::AccountNotReported)
        );
        // Whitespace is empty: a blank token source does not make a plan login a token login.
        assert_eq!(with(|r| r.token_source = Some(" ".into())), Ok(()));
    }

    // Given: a run bound to one account and the proofs the service could have returned
    // When: they are verified
    // Then: only the bound account with Extra Usage shown off passes; no proof, another
    //       account or organisation, and Extra Usage on or unknown are each their own refusal
    #[test]
    fn the_credential_must_be_shown_to_belong_to_the_bound_account_with_extra_usage_off() {
        let expected = AccountId::of_uuids("account-1", "org-1");
        let live = LiveProfile::new(PathBuf::from("/nonexistent"), expected.clone());
        let plan = report(Some("Claude Max"));
        assert_eq!(
            live.verify(&plan, Some(&proof("Account-1 ", "ORG-1", Some(false)))),
            Ok(expected)
        );
        assert_eq!(live.verify(&plan, None), Err(AuthRefusal::AccountNotProven));
        assert_eq!(
            live.verify(&plan, Some(&proof("account-2", "org-1", Some(false)))),
            Err(AuthRefusal::AccountMismatch)
        );
        assert_eq!(
            live.verify(&plan, Some(&proof("account-1", "org-2", Some(false)))),
            Err(AuthRefusal::AccountMismatch)
        );
        assert_eq!(
            live.verify(&plan, Some(&proof("account-1", "org-1", Some(true)))),
            Err(AuthRefusal::ExtraUsageNotExcluded)
        );
        assert_eq!(
            live.verify(&plan, Some(&proof("account-1", "org-1", None))),
            Err(AuthRefusal::ExtraUsageNotExcluded)
        );
        // A proof does not make a non-plan sign-in a plan login.
        assert_eq!(
            live.verify(
                &report(None),
                Some(&proof("account-1", "org-1", Some(false)))
            ),
            Err(AuthRefusal::AccountNotReported)
        );
    }

    #[test]
    fn the_account_id_names_the_account_not_the_spelling() {
        assert_eq!(
            AccountId::of_uuids(" A-1", "O-1"),
            AccountId::of_uuids("a-1", "o-1 ")
        );
        assert_ne!(
            AccountId::of_uuids("a-1", "o-1"),
            AccountId::of_uuids("a-1", "o-2")
        );
        let id = AccountId::of_uuids("a-1", "o-1");
        assert!(id.as_str().starts_with("acct-") && id.as_str().len() == 5 + 32);
    }
}
