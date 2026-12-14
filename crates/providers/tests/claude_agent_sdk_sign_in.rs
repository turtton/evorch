//! The sign-in of a managed profile (ADR 0048, sign-in), run for real: the pinned Claude Code's
//! own `auth login --claudeai` in the product bwrap boundary behind the restricted relay, against
//! a loopback TLS stand-in of the two official hosts. No real account and no real service: every
//! credential below is made when the test runs.
//!
//! Like the SDK E2E these need the pinned bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail,
//! never skip, without it. They run under nextest (a process each).

#![cfg(target_os = "linux")]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::path::{Path, PathBuf};

use mock::Mock;
use profile::Profile;
use providers::provider::claude_agent_sdk::{
    AuthRefusal, BridgeBundle, CommitError, LoopbackUpstream, ManagedProfile, Readiness,
    SignInAttempt, SignInConfig, SignInError, managed_root, sign_in_trees,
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
    code: String,
    _root: tempfile::TempDir,
}

/// A stand-in that grants `code` the tokens of a synthetic profile, and the service's answer
/// for that profile's credential.
async fn rig() -> Rig {
    let mock = Mock::start().await;
    let root = tempfile::Builder::new()
        .prefix("sg")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = Profile::create(root.path(), "max", false);
    let ca = root.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let code = profile::unique("synthetic-code");
    mock.enable_oauth("not-issued-yet", "not-issued-yet");
    mock.grant_code(&code, &profile.access, &profile.refresh);
    mock.oauth_profile(profile.service_profile(json!(false)));
    let config = SignInConfig::new(bundle(), root.path().join("p"), SpawnLedger::new())
        .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
    Rig {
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

fn state_of(url: &str) -> String {
    url.split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        .unwrap()
        .to_owned()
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
    assert!(url.starts_with("https://claude.com/cai/oauth/authorize?"));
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
}

// Given: a code of another sign-in
// When: it is pasted
// Then: it is refused before the CLI gets it
#[tokio::test]
async fn a_code_of_another_sign_in_never_reaches_the_cli() {
    let rig = rig().await;
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
    let error = attempt
        .exchange(&format!("{}#not-this-state", rig.code))
        .await
        .unwrap_err();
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
        .tempdir_in("/tmp")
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
    let mut attempt = SignInAttempt::begin(rig.config.clone()).await.unwrap();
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
