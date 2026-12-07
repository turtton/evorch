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
//!   of its own, apart from the run's transcript directory.
//! - `<store>/.oauth_refresh.lock`, a lock directory (stale after 60 s, touched every 5 s) taken
//!   around a refresh. It lives in the shared profile directory, so two sessions of one profile
//!   exclude each other there, whatever their PID namespaces.
//! - `<config>/.claude.json` (`oauthAccount`): the account metadata the CLI reports. It is a
//!   projection written by the launcher into the run's directory; nothing else of the profile's
//!   global configuration is copied.
//! - A refresh posts the refresh token to `https://platform.claude.com/v1/oauth/token` (JSON,
//!   `grant_type=refresh_token`); inference and profile lookups go to `api.anthropic.com`.
//!   Those two `host:443` pairs are the only destinations the relay allows.

use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::protocol::AccountReport;

const CREDENTIALS_FILE: &str = ".credentials.json";
const ACCOUNT_FILE: &str = ".claude.json";
const MAX_ACCOUNT_BYTES: u64 = 64 * 1024;
const MAX_OAUTH_ACCOUNT_BYTES: usize = 16 * 1024;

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
    #[error("the profile directory holds no credential file")]
    CredentialsMissing,
    #[error("the credential file is not a private regular file")]
    CredentialsNotPrivate,
    #[error("the profile holds no readable account record")]
    AccountRecordMissing,
    #[error("the profile's account record is malformed")]
    AccountRecordMalformed,
    #[error("the profile overlaps the run's own directories")]
    OverlapsRun,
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
    #[error("the profile is signed in as a different account than the run is bound to")]
    AccountMismatch,
}

/// A non-secret identifier of an account: a digest of what the CLI reports as its e-mail
/// address and organisation. It names the account, not the profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountId(String);

impl AccountId {
    /// The identifier of the account the report names, or `None` without an e-mail address.
    pub fn of_report(report: &AccountReport) -> Option<Self> {
        let email = report.email.as_deref()?.trim().to_lowercase();
        if email.is_empty() {
            return None;
        }
        let organization = report
            .organization
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        Some(Self::digest(&email, &organization))
    }

    pub fn digest(email: &str, organization: &str) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(email.as_bytes());
        hasher.update([0]);
        hasher.update(organization.as_bytes());
        let hex: String = hasher
            .finalize()
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self(format!("acct-{hex}"))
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

/// A dedicated profile the launch signs in with, and the account the run is bound to.
#[derive(Clone)]
pub struct LiveProfile {
    dir: PathBuf,
    expected: AccountId,
    pub(super) endpoints: Endpoints,
}

impl LiveProfile {
    /// `dir` is the credential store of the dedicated profile (the directory the official
    /// login wrote to); `expected` the account the run is bound to: the saved binding on a
    /// resume, the account the user chose for a new run.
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

    /// Checks the profile on disk and writes the account projection into the run's config
    /// directory. Reads no credential: only that the credential file exists and is private.
    ///
    /// # Errors
    /// [`AuthRefusal::Profile`] with the problem found.
    pub(super) fn prepare(&self, run_config_dir: &Path) -> Result<(), AuthRefusal> {
        let refuse = |problem| AuthRefusal::Profile(problem);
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
        let credentials = match std::fs::symlink_metadata(self.dir.join(CREDENTIALS_FILE)) {
            Ok(meta) => meta,
            Err(_) => return Err(refuse(ProfileProblem::CredentialsMissing)),
        };
        if !credentials.is_file() || credentials.permissions().mode() & 0o077 != 0 {
            return Err(refuse(ProfileProblem::CredentialsNotPrivate));
        }
        let oauth_account = read_oauth_account(&self.dir.join(ACCOUNT_FILE))?;
        write_projection(run_config_dir, oauth_account)
    }

    /// Matches what the CLI reports against the plan-login rule and the run's binding. This
    /// runs before the first input of the session is handed over.
    ///
    /// # Errors
    /// The refusal that applies; a report that cannot be classified is refused, never accepted.
    pub(super) fn verify(&self, report: &AccountReport) -> Result<AccountId, AuthRefusal> {
        classify(report)?;
        let actual = AccountId::of_report(report).ok_or(AuthRefusal::AccountNotReported)?;
        if actual != self.expected {
            return Err(AuthRefusal::AccountMismatch);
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

fn read_oauth_account(path: &Path) -> Result<Map<String, Value>, AuthRefusal> {
    let missing = AuthRefusal::Profile(ProfileProblem::AccountRecordMissing);
    let malformed = AuthRefusal::Profile(ProfileProblem::AccountRecordMalformed);
    let meta = std::fs::symlink_metadata(path).map_err(|_| missing)?;
    if !meta.is_file() {
        return Err(missing);
    }
    if meta.len() > MAX_ACCOUNT_BYTES {
        return Err(malformed);
    }
    let text = std::fs::read_to_string(path).map_err(|_| missing)?;
    let value: Value = serde_json::from_str(&text).map_err(|_| malformed)?;
    let account = value
        .get("oauthAccount")
        .and_then(Value::as_object)
        .ok_or(malformed)?;
    if serde_json::to_vec(account).map_or(usize::MAX, |bytes| bytes.len()) > MAX_OAUTH_ACCOUNT_BYTES
    {
        return Err(malformed);
    }
    Ok(account.clone())
}

/// Writes `oauthAccount` into the run's `.claude.json`, keeping whatever else the CLI of an
/// earlier session of the run recorded there.
fn write_projection(run_config_dir: &Path, account: Map<String, Value>) -> Result<(), AuthRefusal> {
    let failed = AuthRefusal::Profile(ProfileProblem::AccountRecordMalformed);
    let target = run_config_dir.join(ACCOUNT_FILE);
    let mut document = std::fs::read_to_string(&target)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default();
    document.insert("oauthAccount".to_owned(), Value::Object(account));
    document.insert("hasCompletedOnboarding".to_owned(), Value::Bool(true));
    let bytes = serde_json::to_vec(&Value::Object(document)).map_err(|_| failed)?;
    let temporary = run_config_dir.join(".claude.json.evorch-tmp");
    std::fs::write(&temporary, bytes).map_err(|_| failed)?;
    std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| failed)?;
    std::fs::rename(&temporary, &target).map_err(|_| failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(email: &str, subscription: Option<&str>) -> AccountReport {
        AccountReport {
            email: Some(email.to_owned()),
            organization: Some("Org".to_owned()),
            subscription_type: subscription.map(str::to_owned),
            ..AccountReport::default()
        }
    }

    // Given: the reports a plan login, an API key, an environment token, another provider
    //        and a label this build does not know produce
    // When: they are classified
    // Then: only the known plan labels pass; each other shape is refused with its kind
    #[test]
    fn only_a_known_plan_label_without_a_token_or_key_is_a_plan_login() {
        for plan in PLAN_SUBSCRIPTIONS {
            assert_eq!(classify(&report("a@example.invalid", Some(plan))), Ok(()));
        }
        let with = |edit: fn(&mut AccountReport)| {
            let mut r = report("a@example.invalid", Some("Claude Max"));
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

    #[test]
    fn the_account_id_names_the_account_and_ignores_case_and_blanks() {
        let a = AccountId::of_report(&report("User@Example.invalid ", Some("Claude Max")));
        let b = AccountId::of_report(&report("user@example.invalid", Some("Claude Pro")));
        assert_eq!(a, b);
        let other = AccountId::of_report(&report("other@example.invalid", None));
        assert_ne!(a, other);
        assert_eq!(AccountId::of_report(&report("  ", None)), None);
        let id = a.unwrap();
        assert!(id.as_str().starts_with("acct-") && id.as_str().len() == 5 + 32);
        assert!(!id.as_str().contains("example"));
    }
}
