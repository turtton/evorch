//! The sign-in of a managed profile (ADR 0048, sign-in), run for real: the pinned Claude Code's
//! own `auth login --claudeai` in the product bwrap boundary behind the restricted relay, against
//! a loopback TLS stand-in of the two official hosts. No real account and no real service: every
//! credential below is made when the test runs.
//!
//! Like the SDK E2E these need the pinned bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail,
//! never skip, without it. They run under nextest (a process each).

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/diag.rs"]
mod diag;
#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;
#[path = "claude_agent_sdk_bridge/tree.rs"]
#[allow(dead_code)]
mod tree;

use std::path::{Path, PathBuf};

use diag::{Cli, Entry, contains, scan_tree, stand_in_bundle};
use mock::Mock;
use profile::Profile;
use providers::provider::claude_agent_sdk::{
    AuthRefusal, BridgeBundle, CommitError, CommitStep, LoopbackUpstream, ManagedProfile,
    Readiness, SignInAttempt, SignInConfig, SignInError, fail_commit_at_for_tests, managed_root,
    sign_in_trees,
};
use sandbox::SpawnLedger;
use serde_json::json;

fn bundle() -> BridgeBundle {
    let dir = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect(
        "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip",
    );
    BridgeBundle::open(Path::new(&dir)).expect("bundle")
}

struct Rig {
    mock: Mock,
    profile: Profile,
    config: SignInConfig,
    ledger: SpawnLedger,
    ca: PathBuf,
    mock_addr: std::net::SocketAddr,
    code: String,
    _root: tempfile::TempDir,
}

impl Rig {
    /// The same stand-in, with another managed root and bundle.
    fn config_over(&self, root: PathBuf, bundle: BridgeBundle) -> SignInConfig {
        SignInConfig::new(bundle, root, self.ledger.clone())
            .redirected_to(LoopbackUpstream::new(self.mock_addr, self.ca.clone()).unwrap())
    }
}

/// A stand-in that grants `code` the tokens of a synthetic profile, and the service's answer
/// for that profile's credential.
async fn rig() -> Rig {
    let mock = Mock::start().await;
    let root = tempfile::Builder::new()
        .prefix("sg")
        .tempdir_in(crate::mock::SHORT_TMP)
        .unwrap();
    let profile = Profile::create(root.path(), "max", false);
    let ca = root.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let code = profile::unique("synthetic-code");
    mock.enable_oauth("not-issued-yet", "not-issued-yet");
    mock.grant_code(&code, &profile.access, &profile.refresh);
    mock.oauth_profile(profile.service_profile(json!(false)));
    let ledger = SpawnLedger::new();
    let config = SignInConfig::new(bundle(), root.path().join("p"), ledger.clone())
        .redirected_to(LoopbackUpstream::new(mock.addr, ca.clone()).unwrap());
    Rig {
        mock_addr: mock.addr,
        ca,
        ledger,
        mock,
        profile,
        config,
        code,
        _root: root,
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The state of the page URL. The page of the pinned 2.1.355 is one opaque token and carries
/// none (user decision question-f1be97248255cada769c9d39432d5a70-0); the host then checks only
/// the shape of the input, so a stand-in state is pasted.
fn state_of(url: &str) -> String {
    url.split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        .unwrap_or("stand-in-state-of-an-opaque-page")
        .to_owned()
}

fn is_official_page(url: &str) -> bool {
    url.starts_with("https://claude.com/cai/oauth/authorize?")
        || url.starts_with("https://claude.ai/oauth/authorize?")
}

// Given: the CLI's login in the product sandbox over a stand-in of the two official hosts
// When: the sign-in is begun, the code of the page is pasted, and the credential is checked
// Then: the page is the official one, the exchange reaches only the two hosts, the credential
//       is in the staging store, and the check names the profile's account
#[tokio::test]
async fn the_login_signs_in_over_the_product_sandbox_and_relay() {
    let rig = rig().await;
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let url = attempt.url().to_owned();
    println!("G1 url: {}", url.split('?').next().unwrap());
    assert!(is_official_page(&url), "{url}");
    let input = format!("{}#{}", rig.code, state_of(&url));
    attempt.exchange(&input).await.unwrap();
    println!(
        "G4 cli store: {:?}",
        names(&attempt.staging_for_tests().join("cli"))
    );
    println!(
        "G4 cfg: {:?}",
        names(&attempt.staging_for_tests().join("cfg"))
    );
    println!("G6 body keys: {:?}", rig.mock.code_exchange_shapes());
    println!(
        "G6 fixed values: {:?}",
        rig.mock.code_exchange_fixed_values()
    );
    println!("G3 seen: {:?}", rig.mock.seen_requests());
    let checked = attempt.check().await.unwrap();
    assert_eq!(checked.account, rig.profile.account());
    println!("G8 models: {:?}", checked.models);
    assert!(
        !checked.models.is_empty() && checked.models.iter().all(|id| id.starts_with("claude-")),
        "{:?}",
        checked.models
    );
    println!("G3 seen after check: {:?}", rig.mock.seen_requests());
    attempt.release().await.unwrap();
    let (login_and_check, reaped) = {
        let stats = rig.ledger.child_stats();
        (stats.registered, stats.reaped)
    };
    assert!(login_and_check >= 2, "a login and a check were launched");
    assert_eq!(reaped, login_and_check, "every child was reaped");
    assert_eq!(rig.ledger.child_stats().unconfirmed, 0);
    assert!(
        rig.ledger.children().is_empty(),
        "nothing is left in the ledger"
    );
    assert_eq!(
        sign_in_trees(),
        (0, 1, 0),
        "one tree at a time, none left, none unconfirmed"
    );
}

// Given: a stop of the login tree that cannot be confirmed
// When: the code is exchanged, a check is asked for, the attempt is released and another begins
// Then: the exchange ends as NotStopped, no check launch happens (the service sees no profile
//       lookup), the slot stays held, and the next sign-in is told to restart the core
#[tokio::test]
async fn a_tree_that_cannot_be_confirmed_gone_keeps_the_slot_and_stops_the_next_sign_in() {
    let rig = rig().await;
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &attempt);
    providers::provider::claude_agent_sdk::fail_next_stop_for_tests();
    let error = attempt.exchange(&input).await.unwrap_err();
    assert!(matches!(error, SignInError::NotStopped), "{error:?}");
    let lookups = || {
        rig.mock
            .seen_requests()
            .into_iter()
            .filter(|(_, line)| line.contains("/api/oauth/profile"))
            .count()
    };
    let by_the_login = lookups();
    assert!(matches!(
        attempt.check().await,
        Err(SignInError::NoCredential)
    ));
    assert_eq!(lookups(), by_the_login, "no check launch was made");
    assert!(matches!(
        attempt.release().await,
        Err(SignInError::NotStopped)
    ));
    let (running, _, unconfirmed) = sign_in_trees();
    assert_eq!(
        (running, unconfirmed),
        (1, 1),
        "the count of the tree is kept for good"
    );
    assert!(matches!(
        SignInAttempt::begin(rig.config.clone()).await,
        Err(SignInError::NeedsRestart)
    ));
}

// Given: a managed root whose path is so long that neither the login's nor the check's own work
//        area could hold a relay socket (a unix socket path is at most 107 bytes)
// When: a sign-in runs to its commit
// Then: it completes: the credential, the check and the commit do not depend on the length
#[tokio::test]
async fn a_long_config_dir_does_not_stop_the_sign_in_at_the_relay_socket() {
    let rig = rig().await;
    let mut config_dir = rig._root.path().join("long");
    while config_dir.as_os_str().len() <= 110 {
        config_dir = config_dir.join("segment-of-a-long-path");
    }
    assert!(
        config_dir.as_os_str().len() > 107,
        "the config directory alone is over the limit"
    );
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = managed_root(&config_dir);
    let staging_and_socket = "/signin-0123456789abcdef/probe/relay/e.sock".len();
    assert!(
        root.as_os_str().len() + staging_and_socket > 107,
        "the check's own socket path would not bind"
    );
    let config = rig.config_over(root.clone(), bundle());
    let rig = Rig { config, ..rig };
    let kept = proven(&rig).await;
    let profile = ManagedProfile::locate(&config_dir, "claude-personal");
    kept.commit_into(&profile).unwrap();
    assert_eq!(
        profile.readiness(None),
        Readiness::Ready(rig.profile.account())
    );
}

// Given: a code of another sign-in
// When: it is pasted
// Then: with a page that carries a state it is refused before the CLI gets it; the page of the
//       pinned 2.1.355 carries none (question-f1be97248255cada769c9d39432d5a70-0), so the host
//       can only refuse an input that is not `<code>#<state>` in shape, also before the CLI
#[tokio::test]
async fn a_code_of_another_sign_in_never_reaches_the_cli() {
    let rig = rig().await;
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let stateless = !attempt.url().contains("state=");
    let wrong = if stateless {
        rig.code.clone()
    } else {
        format!("{}#not-this-state", rig.code)
    };
    let error = attempt.exchange(&wrong).await.unwrap_err();
    assert!(matches!(error, SignInError::Input(_)), "{error:?}");
    assert!(rig.mock.code_exchange_shapes().is_empty());
    attempt.release().await.unwrap();
}

fn paste(rig: &Rig, attempt: &SignInAttempt) -> String {
    format!("{}#{}", rig.code, state_of(attempt.url()))
}

/// Every file below `dir` that holds `needle`, by path (links are not followed).
fn files_holding(dir: &Path, needle: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            found.extend(files_holding(&entry.path(), needle));
        } else if kind.is_file()
            && std::fs::read(entry.path())
                .is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
        {
            found.push(entry.path());
        }
    }
    found
}

// Given: a stand-in that refuses the code with a 400
// When: the code is pasted
// Then: the sign-in ends as a rejection, no credential is made, nothing of the attempt is left
//       (the slot is free again) and the error carries neither the code nor a token
#[tokio::test]
async fn a_code_the_service_refuses_ends_the_sign_in_with_nothing_left() {
    let rig = rig().await;
    rig.mock.refuse_code_with(400);
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let staging = attempt.staging_for_tests().to_owned();
    let input = paste(&rig, &attempt);
    let error = attempt.exchange(&input).await.unwrap_err();
    assert!(matches!(error, SignInError::Rejected), "{error:?}");
    let shown = format!("{error} {error:?}");
    assert!(!shown.contains(&rig.code) && !shown.contains(&rig.profile.access));
    assert!(!staging.join("cli/.credentials.json").exists());
    assert!(matches!(
        attempt.check().await,
        Err(SignInError::NoCredential)
    ));
    attempt.release().await.unwrap();
    assert!(!staging.exists(), "the staging area is gone");
    assert_eq!(sign_in_trees().0, 0, "the slot is free");
}

// Given: a stand-in that has gone away after the page was shown
// When: the code is pasted
// Then: the sign-in ends as a failure of the connection or of the CLI, never as a success
#[tokio::test]
async fn a_service_that_cannot_be_reached_ends_the_sign_in() {
    let Rig {
        mock,
        profile,
        config,
        code,
        _root,
        ..
    } = rig().await;
    let mut attempt = SignInAttempt::begin(config).await.unwrap();
    let input = format!("{code}#{}", state_of(attempt.url()));
    drop(mock);
    let error = attempt.exchange(&input).await.unwrap_err();
    println!("unreachable service: {error:?}");
    assert!(
        matches!(error, SignInError::Network | SignInError::CliFailed),
        "{error:?}"
    );
    assert!(
        !format!("{error:?}").contains(&profile.access),
        "no token in the error"
    );
    attempt.release().await.unwrap();
}

// Given: services that show Extra Usage on, and an organisation that is not a plan
// When: the new credential is checked
// Then: each is refused with the rule it broke, and the attempt can still be released
#[tokio::test]
async fn a_credential_that_breaks_the_plan_or_extra_usage_rule_is_refused() {
    let rig = rig().await;
    rig.mock
        .oauth_profile(rig.profile.service_profile(json!(true)));
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &attempt);
    attempt.exchange(&input).await.unwrap();
    let error = attempt.check().await.unwrap_err();
    assert!(
        matches!(
            error,
            SignInError::Refused(AuthRefusal::ExtraUsageNotExcluded)
        ),
        "{error:?}"
    );
    attempt.release().await.unwrap();

    let mut other = rig.profile.service_profile(json!(false));
    other["organization"]["organization_type"] = json!("something_else");
    rig.mock.oauth_profile(other);
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &attempt);
    attempt.exchange(&input).await.unwrap();
    let error = attempt.check().await.unwrap_err();
    println!("not a plan: {error:?}");
    assert!(matches!(error, SignInError::Refused(_)), "{error:?}");
    attempt.release().await.unwrap();
    assert_eq!(sign_in_trees().0, 0);
}

// Given: one sign-in in progress
// When: another begins, and the first ends
// Then: the second is refused as busy, the slot never holds more than one tree, and it is free
//       again once the first is released
#[tokio::test]
async fn there_is_one_sign_in_at_a_time_and_one_tree_of_it() {
    let rig = rig().await;
    let mut first = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    assert!(matches!(
        SignInAttempt::begin(rig.config.clone()).await,
        Err(SignInError::Busy)
    ));
    let input = paste(&rig, &first);
    first.exchange(&input).await.unwrap();
    first.check().await.unwrap();
    first.release().await.unwrap();
    let (running, peak, unconfirmed) = sign_in_trees();
    assert_eq!((running, peak, unconfirmed), (0, 1, 0));
    SignInAttempt::begin(rig.config.clone())
        .await
        .unwrap()
        .release()
        .await
        .unwrap();
}

// Given: a profile that is bound to one account
// When: another account's sign-in is checked and committed
// Then: the commit is refused, and the first account's credential is as it was
#[tokio::test]
async fn another_account_never_replaces_the_stored_credential() {
    let rig = rig().await;
    let managed_root = tempfile::Builder::new()
        .prefix("mp")
        .tempdir_in(crate::mock::SHORT_TMP)
        .unwrap();
    let managed = ManagedProfile::locate(managed_root.path(), "claude-personal");
    let mut first = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &first);
    first.exchange(&input).await.unwrap();
    let account = first.check().await.unwrap().account;
    assert_eq!(account, rig.profile.account());
    managed.commit(&account, &first.checked_store()).unwrap();
    first.release().await.unwrap();
    assert_eq!(managed.readiness(None), Readiness::Ready(account.clone()));
    let before = std::fs::read(managed.store().join(".credentials.json")).unwrap();

    let stranger = Profile::create(rig._root.path(), "max", false);
    rig.mock
        .grant_code(&rig.code, &stranger.access, &stranger.refresh);
    rig.mock
        .oauth_profile(stranger.service_profile(json!(false)));
    let mut second = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &second);
    second.exchange(&input).await.unwrap();
    let found = second.check().await.unwrap().account;
    assert_ne!(found, account);
    assert!(matches!(
        managed.commit(&found, &second.checked_store()),
        Err(CommitError::DifferentAccount)
    ));
    second.release().await.unwrap();
    assert_eq!(
        std::fs::read(managed.store().join(".credentials.json")).unwrap(),
        before
    );
    assert_eq!(managed.readiness(None), Readiness::Ready(account));
}

// Given: a profile directory that is reached through a link, and one that others can rename in
// When: a sign-in begins
// Then: it is refused before any process exists, and the slot is free
#[tokio::test]
async fn a_staging_area_below_a_link_or_a_loose_directory_is_refused() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let rig = rig().await;
    let real = rig._root.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = rig._root.path().join("link");
    symlink(&real, &link).unwrap();
    let linked = SignInConfig::new(bundle(), link.join("p"), SpawnLedger::new());
    assert!(SignInAttempt::begin(linked).await.is_err());

    let loose = rig._root.path().join("loose");
    std::fs::create_dir(&loose).unwrap();
    std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o777)).unwrap();
    let in_loose = SignInConfig::new(bundle(), loose, SpawnLedger::new());
    assert!(SignInAttempt::begin(in_loose).await.is_err());
    assert_eq!(sign_in_trees().0, 0);
}

// Given: a finished sign-in
// When: everything it left is scanned for the code that was pasted
// Then: the code is nowhere on disk
#[tokio::test]
async fn the_pasted_code_is_nowhere_on_disk_afterwards() {
    let rig = rig().await;
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &attempt);
    attempt.exchange(&input).await.unwrap();
    let staging = attempt.staging_for_tests().to_owned();
    assert_eq!(files_holding(&staging, &rig.code), Vec::<PathBuf>::new());
    attempt.release().await.unwrap();
    assert_eq!(
        files_holding(rig._root.path().join("p").as_path(), &rig.code),
        Vec::<PathBuf>::new()
    );
}

/// Signs in on the stand-in and keeps what the check proved.
async fn proven(rig: &Rig) -> providers::provider::claude_agent_sdk::ProvenSignIn {
    proven_with(rig, rig.config.clone()).await
}

async fn proven_with(
    rig: &Rig,
    config: SignInConfig,
) -> providers::provider::claude_agent_sdk::ProvenSignIn {
    let mut attempt = SignInAttempt::begin(config).await.unwrap();
    let input = paste(rig, &attempt);
    attempt.exchange(&input).await.unwrap();
    let checked = attempt.check().await.unwrap();
    attempt.prove(checked).await.unwrap()
}

// Given: a stand-in that serves an organisation's managed settings with `availableModels`
// When: the sign-in is checked
// Then: the offered ids are well formed either way; the list is recorded as the gate's reference
//       value (G8) and is not a pass condition
#[tokio::test]
async fn the_models_of_a_sign_in_are_ids_of_the_claude_family_without_repeats() {
    let rig = rig().await;
    rig.mock.claude_code_settings(json!({
        "availableModels": ["claude-sonnet-5-5"],
    }));
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let input = paste(&rig, &attempt);
    attempt.exchange(&input).await.unwrap();
    let checked = attempt.check().await.unwrap();
    println!(
        "G8 models with managed availableModels: {:?}",
        checked.models
    );
    assert!(!checked.models.is_empty());
    let asked: Vec<_> = rig
        .mock
        .seen_requests()
        .into_iter()
        .filter(|(_, line)| line.contains("/api/claude_code/"))
        .collect();
    println!("G8 managed settings requests: {asked:?}");
    let mut once = checked.models.clone();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), checked.models.len(), "no repeats");
    assert!(checked.models.len() <= providers::provider::claude_agent_sdk::MAX_MODELS);
    attempt.release().await.unwrap();
}

// Given: a sign-in that was proven before any provider had a name
// When: its area is looked at, prechecked against two names, then committed into one
// Then: the area is directly in the managed root and holds no profile; nothing is written by the
//       precheck; the commit makes the profile ready and removes the area, and a second discard
//       is no error
#[tokio::test]
async fn a_proven_sign_in_waits_in_the_root_and_becomes_a_profile_on_commit() {
    let rig = rig().await;
    let config_dir = rig._root.path().join("p").parent().unwrap().to_owned();
    let root = managed_root(&config_dir);
    let config = rig.config.clone().with_root(root.clone());
    let rig = Rig { config, ..rig };
    let kept = proven(&rig).await;
    let areas: Vec<_> = names(&root);
    assert_eq!(areas.len(), 1, "{areas:?}");
    assert!(areas[0].starts_with("signin-"), "{areas:?}");
    assert_eq!(sign_in_trees().0, 0, "the slot is free while it is kept");
    assert_eq!(kept.account(), &rig.profile.account());

    let first = ManagedProfile::locate(&config_dir, "claude-personal");
    let second = ManagedProfile::locate(&config_dir, "claude-work");
    kept.precheck(&first).unwrap();
    kept.precheck(&second).unwrap();
    assert!(!first.dir().exists() && !second.dir().exists());

    kept.commit_into(&first).unwrap();
    assert_eq!(
        first.readiness(None),
        Readiness::Ready(rig.profile.account())
    );
    assert_eq!(
        names(&root).len(),
        1,
        "only the profile is left in the root"
    );
    assert!(names(&root)[0].starts_with("p-"));

    let again = proven(&rig).await;
    again.precheck(&first).unwrap();
    again.discard().unwrap();
    assert_eq!(names(&root).len(), 1, "the dropped area is gone");
}

// Given: a proven sign-in and a profile that is bound to another account, or has lost its record
// When: the sign-in is prechecked and committed
// Then: both are refused, the profile is as it was, and the area is removed all the same
#[tokio::test]
async fn a_proven_sign_in_is_refused_by_another_accounts_profile_and_by_a_lost_record() {
    let rig = rig().await;
    let config_dir = rig._root.path().join("p").parent().unwrap().to_owned();
    let root = managed_root(&config_dir);
    let config = rig.config.clone().with_root(root.clone());
    let rig = Rig { config, ..rig };
    let bound = ManagedProfile::locate(&config_dir, "claude-personal");
    let first = proven(&rig).await;
    first.commit_into(&bound).unwrap();
    let before = std::fs::read(bound.store().join(".credentials.json")).unwrap();

    let stranger = Profile::create(rig._root.path(), "max", false);
    rig.mock
        .grant_code(&rig.code, &stranger.access, &stranger.refresh);
    rig.mock
        .oauth_profile(stranger.service_profile(json!(false)));
    let other = proven(&rig).await;
    assert!(matches!(
        other.precheck(&bound),
        Err(CommitError::DifferentAccount)
    ));
    assert!(matches!(
        other.commit_into(&bound),
        Err(CommitError::DifferentAccount)
    ));
    assert_eq!(
        std::fs::read(bound.store().join(".credentials.json")).unwrap(),
        before
    );
    assert_eq!(names(&root), [names(&root)[0].clone()], "the area is gone");

    std::fs::remove_file(bound.dir().join("account")).unwrap();
    let again = proven(&rig).await;
    assert!(matches!(
        again.commit_into(&bound),
        Err(CommitError::Unbound(_))
    ));
    assert_eq!(
        std::fs::read(bound.store().join(".credentials.json")).unwrap(),
        before,
        "a lost record never lets the store be replaced"
    );
    assert!(names(&root).iter().all(|name| name.starts_with("p-")));
}

// Given: a proven sign-in whose root is reached through a link, and areas of foreign names
// When: they are discarded
// Then: the link is refused and nothing behind it is touched, and a name that is not the host's
//       shape is never removed
#[tokio::test]
async fn discarding_never_follows_a_link_or_removes_a_foreign_name() {
    use std::os::unix::fs::symlink;
    let rig = rig().await;
    let config_dir = rig._root.path().join("p").parent().unwrap().to_owned();
    let root = managed_root(&config_dir);
    let config = rig.config.clone().with_root(root.clone());
    let rig = Rig { config, ..rig };
    let kept = proven(&rig).await;
    let area = root.join(names(&root).remove(0));
    let moved = rig._root.path().join("moved-root");
    std::fs::rename(&root, &moved).unwrap();
    symlink(&moved, &root).unwrap();
    assert!(kept.discard().is_err(), "a link on the way is refused");
    assert!(moved.join(area.file_name().unwrap()).exists());
    std::fs::remove_file(&root).unwrap();
    std::fs::rename(&moved, &root).unwrap();

    std::fs::create_dir(root.join("signin-not-ours")).unwrap();
    std::fs::create_dir(root.join("keep")).unwrap();
    providers::provider::claude_agent_sdk::clean_leftovers(&root);
    assert!(root.join("signin-not-ours").exists() && root.join("keep").exists());
    assert!(!area.exists(), "the host's own area is cleaned at start");
}

// Given: a commit of a proven sign-in that fails at each step in turn, in a managed root that is
//        its own each time
// When: the profile is read, then another sign-in is made and committed
// Then: the profile is never ready after a failure (unbound before the record is renamed, bound
//       and without a credential after), the staging area and any temporary record are gone, and
//       the new sign-in completes it
#[tokio::test]
async fn a_failed_commit_leaves_no_ready_profile_and_the_next_sign_in_recovers() {
    let rig = rig().await;
    let account = rig.profile.account();
    let unbound = Readiness::SignInRequired { bound: None };
    let bound = Readiness::SignInRequired {
        bound: Some(account.clone()),
    };
    let cases = [
        (CommitStep::RecordWrite, unbound.clone()),
        (CommitStep::RecordSync, unbound.clone()),
        (CommitStep::RecordRename, unbound),
        (CommitStep::DirectorySync, bound.clone()),
        (CommitStep::StoreMake, bound.clone()),
        (CommitStep::StoreDirectorySync, bound.clone()),
        (CommitStep::StoreCheck, bound.clone()),
        (CommitStep::CredentialRename, bound),
    ];
    for (n, (at, after)) in cases.into_iter().enumerate() {
        let config_dir = rig._root.path().join(format!("case-{n}"));
        std::fs::create_dir_all(&config_dir).unwrap();
        let root = managed_root(&config_dir);
        let config = rig.config_over(root.clone(), bundle());
        let profile = ManagedProfile::locate(&config_dir, "claude-personal");
        let kept = proven_with(&rig, config.clone()).await;
        fail_commit_at_for_tests(Some(at));
        let failed = kept.commit_into(&profile);
        assert!(
            matches!(failed, Err(CommitError::Io(_))),
            "{at:?}: {failed:?}"
        );
        assert_eq!(profile.readiness(None), after, "{at:?}");
        let left = names(&root);
        assert!(
            left.iter().all(|name| name.starts_with("p-")),
            "{at:?}: the staging area is gone: {left:?}"
        );
        let in_profile = names(profile.dir());
        assert!(
            in_profile
                .iter()
                .all(|name| !name.starts_with("account.tmp.")),
            "{at:?}: {in_profile:?}"
        );
        proven_with(&rig, config)
            .await
            .commit_into(&profile)
            .unwrap();
        assert_eq!(
            profile.readiness(None),
            Readiness::Ready(account.clone()),
            "{at:?}"
        );
    }
}

/// Every event of this process, formatted: what a diagnostic of the sign-in would have been.
fn log() -> &'static std::sync::Arc<std::sync::Mutex<Vec<u8>>> {
    static LOG: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<Vec<u8>>>> =
        std::sync::OnceLock::new();
    LOG.get_or_init(|| {
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buffer);
                Ok(buffer.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let shared = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = std::sync::Arc::clone(&shared);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || Sink(std::sync::Arc::clone(&writer)))
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        shared
    })
}

// Given: a sign-in that succeeds end to end, with the bridge's two pipes kept by a tee in the
//        login launch and in the check launch
// When: the log, both launches' pipes, the results' text and the managed root are scanned for the
//       pasted code and for the access and refresh tokens the service granted
// Then: the code is on the wire only as the one `login_code` frame to the bridge (the control that
//       the scan can see it), and neither the code nor a token is in the log, in any frame the
//       bridge sent, in the check's input, in the results, or (the code) on disk after the commit
#[tokio::test(flavor = "multi_thread")]
async fn a_successful_sign_in_leaves_the_code_and_the_tokens_in_no_log_and_no_frame() {
    let log = log();
    let rig = rig().await;
    let stub = profile::private_dir();
    let tee = stand_in_bundle(stub.path(), Entry::Tee, Cli::PassThrough);
    let config_dir = rig._root.path().join("tee");
    std::fs::create_dir_all(&config_dir).unwrap();
    let root = managed_root(&config_dir);
    let config = rig.config_over(root.clone(), tee);
    let mut attempt = SignInAttempt::begin(config).await.unwrap();
    let input = paste(&rig, &attempt);
    attempt.exchange(&input).await.unwrap();
    let checked = attempt.check().await.unwrap();
    let staging = attempt.staging_for_tests().to_owned();
    let read =
        |path: PathBuf| std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let login_out = read(staging.join("cfg").join(diag::TEE_OUT));
    let login_in = read(staging.join("cfg").join(diag::TEE_IN));
    let check_out = read(staging.join("probe/config").join(diag::TEE_OUT));
    let check_in = read(staging.join("probe/config").join(diag::TEE_IN));
    let shown = format!("{checked:?}");
    tracing::info!("the control of the log capture");
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        logged.contains("the control of the log capture"),
        "the log was captured"
    );

    assert!(
        contains(&login_in, &rig.code),
        "the control: the code is the login_code frame"
    );
    let secrets = [
        rig.code.clone(),
        rig.profile.access.clone(),
        rig.profile.refresh.clone(),
    ];
    for secret in &secrets {
        for (place, bytes) in [
            ("login_out", &login_out),
            ("check_out", &check_out),
            ("check_in", &check_in),
            ("log", &logged.clone().into_bytes()),
            ("shown", &shown.clone().into_bytes()),
        ] {
            assert!(!contains(bytes, secret), "{place} holds a secret");
        }
    }
    for token in [&rig.profile.access, &rig.profile.refresh] {
        assert!(!contains(&login_in, token), "login_in holds a token");
    }

    let proven = attempt.prove(checked).await.unwrap();
    let profile = ManagedProfile::locate(&config_dir, "claude-personal");
    proven.commit_into(&profile).unwrap();
    let scan = scan_tree(&root, std::slice::from_ref(&rig.code), &[]).unwrap();
    assert!(scan.files > 0 && scan.hits.is_empty(), "{scan:?}");
    let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(!logged.contains(&rig.code) && !logged.contains(&rig.profile.access));
}
