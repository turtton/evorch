//! Stage 1C: the live launch of the resident SDK bridge, run for real (product bwrap
//! boundary, pinned bundle, restricted relay) against a synthetic dedicated profile and a
//! loopback TLS stand-in for the official hosts. No real account, no real service: every
//! credential below is made when the test runs.
//!
//! These tests are part of the cache gate (non-ignored); like the SDK E2E they need the pinned
//! bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail, never skip, without it.

#![cfg(target_os = "linux")]

#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/tree.rs"]
#[allow(dead_code)]
mod tree;

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use mock::Mock;
use providers::provider::claude_agent_sdk::{
    AccountId, AuthKind, AuthLaunch, AuthRefusal, BridgeBundle, BridgeConfig, BridgeError,
    BridgeFrame, BridgeSession, CatalogTool, LiveProfile, LoopbackUpstream, ProfileProblem,
};
use sandbox::SpawnLedger;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(90);

fn bundle() -> BridgeBundle {
    let dir = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect(
        "EVORCH_CLAUDE_AGENT_SDK_BUNDLE must name the output of `nix build .#claude-agent-sdk-bridge`; these tests never skip",
    );
    BridgeBundle::open(Path::new(&dir)).expect("bundle")
}

fn catalog() -> Vec<CatalogTool> {
    vec![CatalogTool {
        name: "read_file".to_owned(),
        description: "Host tool read_file.".to_owned(),
        input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
    }]
}

fn private_dir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("sdkp")
        .tempdir_in(std::env::temp_dir())
        .unwrap()
}

fn private(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// A dedicated profile as the official login leaves it, with tokens made now.
struct Profile {
    dir: PathBuf,
    email: String,
    organization: String,
    access: String,
    refresh: String,
}

fn unique(kind: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    format!("{kind}-{}-{nanos:x}", NEXT.fetch_add(1, Ordering::Relaxed))
}

impl Profile {
    fn create(root: &Path, subscription: &str, expired: bool) -> Self {
        let dir = root.join("profile");
        std::fs::create_dir_all(&dir).unwrap();
        private(&dir, 0o700);
        let profile = Self {
            dir,
            email: format!("{}@example.invalid", unique("user")),
            organization: unique("org"),
            access: unique("synthetic-access"),
            refresh: unique("synthetic-refresh"),
        };
        profile.write_credentials(subscription, expired);
        profile.write_account();
        profile
    }

    fn write_credentials(&self, subscription: &str, expired: bool) {
        let expires_at: i64 = if expired { 1_000 } else { 4_102_444_800_000 };
        let credentials = json!({"claudeAiOauth": {
            "accessToken": self.access,
            "refreshToken": self.refresh,
            "expiresAt": expires_at,
            "scopes": ["user:inference", "user:profile"],
            "subscriptionType": subscription,
            "rateLimitTier": "default_claude_max_5x",
        }});
        let file = self.dir.join(".credentials.json");
        std::fs::write(&file, credentials.to_string()).unwrap();
        private(&file, 0o600);
    }

    fn write_account(&self) {
        let record = json!({"oauthAccount": {
            "accountUuid": unique("uuid"),
            "emailAddress": self.email,
            "organizationUuid": unique("orguuid"),
            "organizationName": self.organization,
            "displayName": "Synthetic",
            "hasExtraUsageEnabled": false,
            "billingType": "stripe_subscription",
            "accountCreatedAt": "2024-01-01T00:00:00Z",
            "subscriptionCreatedAt": "2024-01-01T00:00:00Z",
            "ccOnboardingFlags": {},
        }});
        let file = self.dir.join(".claude.json");
        std::fs::write(&file, record.to_string()).unwrap();
        private(&file, 0o600);
    }

    fn account(&self) -> AccountId {
        AccountId::digest(
            &self.email.to_lowercase(),
            &self.organization.to_lowercase(),
        )
    }

    fn credentials(&self) -> Value {
        serde_json::from_slice(&std::fs::read(self.dir.join(".credentials.json")).unwrap()).unwrap()
    }
}

struct Launch {
    session: Result<BridgeSession, BridgeError>,
    ledger: SpawnLedger,
    _dir: tempfile::TempDir,
}

async fn launch(mock: &Mock, profile: &Profile, expected: AccountId) -> Launch {
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let live = LiveProfile::new(profile.dir.clone(), expected)
        .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
    let config = BridgeConfig::live(
        bundle(),
        dir.path().join("session"),
        "claude-sonnet-4-6".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        ledger.clone(),
        live,
    );
    Launch {
        session: BridgeSession::start(config).await,
        ledger,
        _dir: dir,
    }
}

async fn until(
    session: &mut BridgeSession,
    mut stop: impl FnMut(&BridgeFrame) -> bool,
) -> Vec<BridgeFrame> {
    let mut frames = Vec::new();
    loop {
        let frame = tokio::time::timeout(WAIT, session.next_frame())
            .await
            .expect("timed out waiting for a bridge frame")
            .unwrap_or_else(|error| panic!("bridge frame: {error}\nframes so far: {frames:#?}"));
        let done = stop(&frame);
        frames.push(frame);
        if done {
            return frames;
        }
    }
}

async fn run_turn(session: &mut BridgeSession, id: &str, text: &str) -> Vec<BridgeFrame> {
    session.send_turn(id, text).await.unwrap();
    until(session, |f| matches!(f, BridgeFrame::TurnResult { .. })).await
}

fn session_of(launched: &mut Launch) -> &mut BridgeSession {
    match launched.session.as_mut() {
        Ok(session) => session,
        Err(error) => panic!("the live session did not start: {error}"),
    }
}

fn refusal_of(launched: &Launch) -> AuthRefusal {
    match &launched.session {
        Err(BridgeError::Auth(refusal)) => *refusal,
        Err(other) => panic!("expected a typed authentication refusal, got: {other}"),
        Ok(_) => panic!("the launch was accepted, a refusal was expected"),
    }
}

fn reply_of(frames: &[BridgeFrame]) -> String {
    frames
        .iter()
        .filter_map(|f| match f {
            BridgeFrame::Completed { content, .. } => Some(
                content
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found
}

fn run_config(launched: &Launch) -> PathBuf {
    launched._dir.path().join("session").join("config")
}

fn count_in_tree(session: &BridgeSession, needles: &[String]) -> Vec<String> {
    let mut hits = Vec::new();
    let tree = tree::tree(session.host_pid().expect("host pid"));
    let mut readable_environ = 0;
    for process in &tree {
        for (what, bytes) in [
            (
                "argv",
                std::fs::read(format!("/proc/{}/cmdline", process.pid)),
            ),
            (
                "environ",
                std::fs::read(format!("/proc/{}/environ", process.pid)),
            ),
        ] {
            let Ok(bytes) = bytes else { continue };
            if what == "environ" && !bytes.is_empty() {
                readable_environ += 1;
            }
            let text = String::from_utf8_lossy(&bytes);
            hits.extend(
                needles
                    .iter()
                    .filter(|needle| text.contains(needle.as_str()))
                    .map(|needle| format!("{what} of {} holds {needle}", process.comm)),
            );
        }
    }
    assert!(
        readable_environ >= 2,
        "the environment of the tree must be inspectable, or the check proves nothing: {tree:?}"
    );
    hits
}

// ---- one live session ------------------------------------------------------------

// Given: a synthetic profile whose access token has expired, and test hosts standing in for
//        the two official ones
// When: the live launcher starts a session and one turn is run
// Then: the CLI refreshed once at platform.claude.com, the rotated tokens are in the profile's
//       store (mode 0600) and nowhere in the run's own directory, inference carried the new
//       access token, and the relay opened tunnels to the two official host:port pairs only
#[tokio::test(flavor = "multi_thread")]
async fn an_expired_profile_is_refreshed_through_the_official_hosts_and_infers() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    mock.enable_oauth(&profile.access, &profile.refresh);
    let (old_access, old_refresh) = (profile.access.clone(), profile.refresh.clone());
    let mut launched = launch(&mock, &profile, profile.account()).await;
    let run_dir = run_config(&launched);
    let session = session_of(&mut launched);

    let frames = run_turn(session, "t1", "hello").await;
    assert_eq!(reply_of(&frames), "Mock reply to message 1");

    let oauth = mock.oauth_stats();
    assert_eq!(oauth.grants, 1, "one refresh");
    assert_eq!(oauth.refused_refresh_tokens, 0);
    assert_eq!(oauth.unauthorized_messages, 0);
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(mock.bearers()[0].as_deref(), Some(oauth.access.as_str()));
    assert_ne!(oauth.access, old_access);
    let hosts: Vec<String> = mock
        .seen_requests()
        .into_iter()
        .filter(|(_, line)| line.contains("/v1/oauth/token"))
        .map(|(host, _)| host)
        .collect();
    assert_eq!(hosts, vec!["platform.claude.com".to_owned()]);

    let stored = profile.credentials();
    assert_eq!(stored["claudeAiOauth"]["accessToken"], oauth.access);
    assert_eq!(stored["claudeAiOauth"]["refreshToken"], oauth.refresh);
    assert_ne!(
        stored["claudeAiOauth"]["refreshToken"],
        old_refresh.as_str()
    );
    let mode = std::fs::metadata(profile.dir.join(".credentials.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // The authentication surface is a mount of its own: nothing of it is in the run's area.
    let leaked: Vec<PathBuf> = files_under(&run_dir)
        .into_iter()
        .filter(|path| {
            path.file_name().is_some_and(|n| n == ".credentials.json")
                || std::fs::read_to_string(path).is_ok_and(|text| {
                    [&old_access, &old_refresh, &oauth.access, &oauth.refresh]
                        .iter()
                        .any(|token| text.contains(token.as_str()))
                })
        })
        .collect();
    assert_eq!(leaked, Vec::<PathBuf>::new());
    let projection: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(projection["oauthAccount"]["emailAddress"], profile.email);

    let stats = session.egress_stats();
    assert_eq!(stats.denied, 0, "{stats:?}");
    let destinations: Vec<&str> = stats
        .allowed_destinations
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        destinations,
        vec!["api.anthropic.com:443", "platform.claude.com:443"]
    );

    // No built-in tool, no external MCP server, exactly the evorch one.
    let servers = &session.ready().mcp_servers;
    assert_eq!(servers.len(), 1, "{servers:?}");
    assert_eq!(
        (servers[0].name.as_str(), servers[0].status.as_str()),
        ("evorch", "connected")
    );
    let init_tools: Vec<&Vec<String>> = frames
        .iter()
        .filter_map(|f| match f {
            BridgeFrame::SessionInit { tools, .. } => Some(tools),
            _ => None,
        })
        .collect();
    assert_eq!(init_tools, vec![&vec!["mcp__evorch__read_file".to_owned()]]);
    assert_eq!(
        session.identity().isolation.interfaces,
        vec!["lo".to_owned()]
    );
    assert!(
        session
            .identity()
            .isolation
            .direct
            .values()
            .all(|outcome| outcome == "ENETUNREACH")
    );
}

// ---- S4: one profile, several sessions ------------------------------------------------

// Given: an expired profile and a token endpoint that rotates the refresh token at every
//        grant and refuses the old one, answering slowly so that the refreshes overlap
// When: two sessions start at the same time from the profile, and then a third one later
// Then: both infer, no stale refresh token is ever posted (the endpoint refused none), the
//       profile holds the last rotation, and the third session starts and infers with it
#[tokio::test(flavor = "multi_thread")]
async fn two_sessions_of_one_expired_profile_start_together_and_a_third_follows() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    mock.enable_oauth(&profile.access, &profile.refresh);
    mock.oauth_delay(1500);

    let (first, second) = tokio::join!(
        launch(&mock, &profile, profile.account()),
        launch(&mock, &profile, profile.account())
    );
    let (mut first, mut second) = (first, second);
    let a = run_turn(session_of(&mut first), "ta", "hello a").await;
    let b = run_turn(session_of(&mut second), "tb", "hello b").await;
    assert!(reply_of(&a).starts_with("Mock reply"), "{a:#?}");
    assert!(reply_of(&b).starts_with("Mock reply"), "{b:#?}");

    let oauth = mock.oauth_stats();
    assert_eq!(
        oauth.refused_refresh_tokens, 0,
        "a stale refresh token was posted"
    );
    assert_eq!(oauth.unauthorized_messages, 0);
    assert_eq!(
        oauth.grants, 1,
        "the second session found the first one's rotation"
    );
    assert_eq!(mock.requests().len(), 2);
    let stored = profile.credentials();
    assert_eq!(stored["claudeAiOauth"]["refreshToken"], oauth.refresh);
    assert_eq!(stored["claudeAiOauth"]["accessToken"], oauth.access);

    // Later, from the same profile: a new session needs no refresh and infers.
    let mut third = launch(&mock, &profile, profile.account()).await;
    let c = run_turn(session_of(&mut third), "tc", "hello c").await;
    assert!(reply_of(&c).starts_with("Mock reply"), "{c:#?}");
    let after = mock.oauth_stats();
    assert_eq!(after.refused_refresh_tokens, 0);
    assert_eq!(after.unauthorized_messages, 0);
    assert_eq!(mock.requests().len(), 3);
    assert_eq!(mock.bearers(), vec![Some(after.access.clone()); 3]);
}

// Given: a profile that two runs use and a run's own directory
// When: a run ends normally, another dies abnormally (killed without a word), and a
//       thread's run directory is deleted
// Then: after each of the three the profile's credential file is still there, unchanged,
//       and a session started after all of them infers with it
#[tokio::test(flavor = "multi_thread")]
async fn the_profile_outlives_a_run_end_a_crash_and_a_thread_deletion() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    mock.enable_oauth(&profile.access, &profile.refresh);
    let before = std::fs::read(profile.dir.join(".credentials.json")).unwrap();
    let still_there = || {
        assert_eq!(
            std::fs::read(profile.dir.join(".credentials.json")).unwrap(),
            before,
            "the credential file changed or is gone"
        );
        assert!(profile.dir.join(".claude.json").is_file());
    };

    // Run end: the session is shut down by the host.
    let mut ended = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut ended), "t1", "hello").await;
    session_of(&mut ended).kill().await.unwrap();
    still_there();
    drop(ended);
    still_there();

    // Abnormal exit: the group is killed from outside while a session is live.
    let mut crashed = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut crashed), "t1", "hello").await;
    let handle = session_of(&mut crashed).kill_handle();
    handle.kill().ok();
    drop(crashed);
    still_there();

    // Thread deletion: the run's whole directory goes.
    let deleted = launch(&mock, &profile, profile.account()).await;
    let run_root = deleted._dir.path().to_path_buf();
    drop(deleted);
    std::fs::remove_dir_all(&run_root).ok();
    assert!(!run_root.exists());
    still_there();

    let mut after = launch(&mock, &profile, profile.account()).await;
    let frames = run_turn(session_of(&mut after), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    assert_eq!(mock.oauth_stats().unauthorized_messages, 0);
}

// Given: one run on a profile whose refresh token the service no longer accepts, and another
//        run on a healthy profile at the same time
// When: both start
// Then: the failed run is an explicit, typed refusal that sent nothing to /v1/messages, and
//       the other run starts, infers and goes on
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_refresh_stops_that_run_only() {
    let mock = Mock::start().await;
    let healthy_root = private_dir();
    let healthy = Profile::create(healthy_root.path(), "max", false);
    let broken_root = private_dir();
    let broken = Profile::create(broken_root.path(), "max", true);
    mock.enable_oauth(&healthy.access, &healthy.refresh);

    let (mut good, bad) = tokio::join!(
        launch(&mock, &healthy, healthy.account()),
        launch(&mock, &broken, broken.account())
    );
    assert_eq!(
        refusal_of(&bad),
        AuthRefusal::NotPlanLogin(AuthKind::NoUsableLogin)
    );
    assert_eq!(mock.oauth_stats().refused_refresh_tokens, 1);

    let frames = run_turn(session_of(&mut good), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    let frames = run_turn(session_of(&mut good), "t2", "hello again").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "only the healthy run inferred");
    assert_eq!(mock.oauth_stats().unauthorized_messages, 0);
    // The refused refresh token is what the CLI itself cleared in the broken profile's store;
    // the healthy profile and its tokens were not touched.
    assert_eq!(broken.credentials()["claudeAiOauth"]["refreshToken"], "");
    assert_eq!(
        healthy.credentials()["claudeAiOauth"]["refreshToken"],
        healthy.refresh
    );
    assert_eq!(bad.ledger.child_stats().unconfirmed, 0);
}

// ---- S3: the account and the kind of sign-in, before the first input -----------------------

// Given: a run bound to one account and a dedicated profile that was signed in again as
//        another account (expired or not)
// When: the launch is started
// Then: it is the typed account-mismatch refusal, the service saw no Messages request, and no
//       process of the launch is left
#[tokio::test(flavor = "multi_thread")]
async fn a_profile_signed_in_again_as_another_account_sends_nothing() {
    for expired in [false, true] {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", expired);
        mock.enable_oauth(&profile.access, &profile.refresh);
        let bound = profile.account();
        // The official login is run again with another account.
        let again = Profile {
            dir: profile.dir.clone(),
            email: format!("{}@example.invalid", unique("another")),
            organization: profile.organization.clone(),
            access: profile.access.clone(),
            refresh: profile.refresh.clone(),
        };
        again.write_account();
        let launched = launch(&mock, &again, bound).await;
        assert_eq!(
            refusal_of(&launched),
            AuthRefusal::AccountMismatch,
            "expired={expired}"
        );
        assert_eq!(mock.requests().len(), 0, "expired={expired}");
        launched.ledger.close_fence();
        launched.ledger.reap_all_children().await.unwrap();
        let stats = launched.ledger.child_stats();
        assert_eq!(
            (stats.unconfirmed, stats.registered == stats.reaped),
            (0, true)
        );
        assert!(
            !launched_message(&launched).contains(&again.email),
            "the refusal names no account"
        );
    }
}

fn launched_message(launched: &Launch) -> String {
    launched
        .session
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default()
}

// Given: sign-ins that are not a plan login (a Console-style login without a subscription,
//        an unknown subscription label)
// When: the launch is started
// Then: each is the typed refusal for its kind, and the service saw no Messages request
#[tokio::test(flavor = "multi_thread")]
async fn a_login_that_is_not_a_plan_login_sends_nothing() {
    for (label, subscription, scopes, kind) in [
        (
            "console",
            Value::Null,
            json!(["org:create_api_key"]),
            AuthKind::NoUsableLogin,
        ),
        (
            "api",
            json!("api"),
            json!(["user:inference", "user:profile"]),
            AuthKind::UnknownPlan,
        ),
    ] {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        let mut credentials = profile.credentials();
        credentials["claudeAiOauth"]["subscriptionType"] = subscription;
        credentials["claudeAiOauth"]["scopes"] = scopes;
        std::fs::write(
            profile.dir.join(".credentials.json"),
            credentials.to_string(),
        )
        .unwrap();
        mock.enable_oauth(&profile.access, &profile.refresh);
        let launched = launch(&mock, &profile, profile.account()).await;
        assert_eq!(
            refusal_of(&launched),
            AuthRefusal::NotPlanLogin(kind),
            "{label}"
        );
        assert_eq!(mock.requests().len(), 0, "{label}");
    }
}

type Case = (&'static str, fn(&Profile), ProfileProblem);

// Given: a profile that cannot be used (no credential file, no account record, a profile
//        directory open to others, a credential file that is a symlink)
// When: the launch is started
// Then: each is its own typed refusal, before any process or relay exists: nothing was spawned
#[tokio::test(flavor = "multi_thread")]
async fn an_unusable_profile_refuses_before_anything_starts() {
    let cases: [Case; 4] = [
        (
            "no credentials",
            |p| std::fs::remove_file(p.dir.join(".credentials.json")).unwrap(),
            ProfileProblem::CredentialsMissing,
        ),
        (
            "no account record",
            |p| std::fs::remove_file(p.dir.join(".claude.json")).unwrap(),
            ProfileProblem::AccountRecordMissing,
        ),
        (
            "open directory",
            |p| private(&p.dir, 0o755),
            ProfileProblem::DirectoryNotPrivate,
        ),
        (
            "symlinked credentials",
            |p| {
                let target = p.dir.join("elsewhere");
                std::fs::rename(p.dir.join(".credentials.json"), &target).unwrap();
                std::os::unix::fs::symlink(&target, p.dir.join(".credentials.json")).unwrap();
            },
            ProfileProblem::CredentialsNotPrivate,
        ),
    ];
    for (label, damage, expected) in cases {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        damage(&profile);
        let launched = launch(&mock, &profile, profile.account()).await;
        assert_eq!(
            refusal_of(&launched),
            AuthRefusal::Profile(expected),
            "{label}"
        );
        assert_eq!(mock.requests().len(), 0, "{label}");
        assert_eq!(
            launched.ledger.child_stats().registered,
            0,
            "{label}: nothing was spawned"
        );
    }
}

// Given: a session that ran under one account and a resume of the same session ID
// When: the resume is started with the binding the run saved, and then with another one
// Then: the first continues the session; the second is the typed mismatch before the
//       resumed session was handed any input (the service gets no further request)
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_session_is_matched_against_the_saved_binding_first() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    mock.enable_oauth(&profile.access, &profile.refresh);
    let session_id = uuid::Uuid::new_v4().to_string();
    let transcripts = private_dir();
    let config_dir = transcripts.path().join("copy");
    let bound = profile.account();

    let start = |expected: AccountId, resume: bool| {
        let (mock, profile, session_id, config_dir) =
            (&mock, &profile, session_id.clone(), config_dir.clone());
        async move {
            let dir = private_dir();
            let ca = dir.path().join("ca.pem");
            std::fs::write(&ca, &mock.ca_pem).unwrap();
            let live = LiveProfile::new(profile.dir.clone(), expected)
                .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
            let mut config = BridgeConfig::live(
                bundle(),
                dir.path().join("session"),
                "claude-sonnet-4-6".to_owned(),
                "Offline test.".to_owned(),
                catalog(),
                SpawnLedger::new(),
                live,
            );
            config.session_id = session_id;
            config.resume = resume;
            config.config_dir = Some(config_dir);
            (BridgeSession::start(config).await, dir)
        }
    };

    let (first, _keep) = start(bound.clone(), false).await;
    let mut first = first.unwrap_or_else(|e| panic!("{e}"));
    run_turn(&mut first, "t1", "remember the number 7").await;
    first.kill().await.unwrap();
    assert_eq!(mock.requests().len(), 1);

    let (resumed, _keep2) = start(bound, true).await;
    let mut resumed = resumed.unwrap_or_else(|e| panic!("the matching resume must start: {e}"));
    run_turn(&mut resumed, "t2", "and now?").await;
    assert_eq!(mock.requests().len(), 2);
    resumed.kill().await.unwrap();

    let other = AccountId::digest("someone-else@example.invalid", "other");
    let (refused, _keep3) = start(other, true).await;
    assert!(
        matches!(
            refused,
            Err(BridgeError::Auth(AuthRefusal::AccountMismatch))
        ),
        "{:?}",
        refused.err().map(|e| e.to_string())
    );
    assert_eq!(mock.requests().len(), 2, "the refused resume sent nothing");
}

// ---- egress and TLS -------------------------------------------------------------------------

// Given: a stand-in whose certificate is valid for another name only
// When: an expired profile is launched and a turn is run (the refresh must reach
//       platform.claude.com, the inference api.anthropic.com)
// Then: the TLS handshake fails in the CLI for both hosts: the stand-in served no request at
//       all, no Messages request exists, no token was granted, and the turn is an error
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_for_another_name_is_not_accepted() {
    let mock = Mock::start_for_names(vec!["not-the-official-host.example".to_owned()]).await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    mock.enable_oauth(&profile.access, &profile.refresh);
    let mut launched = launch(&mock, &profile, profile.account()).await;
    let session = session_of(&mut launched);
    session.send_turn("t1", "hello").await.unwrap();
    let frames = until(session, |f| matches!(f, BridgeFrame::TurnResult { .. })).await;
    assert!(matches!(
        frames.last(),
        Some(BridgeFrame::TurnResult { is_error: true, .. })
    ));
    assert_eq!(mock.seen_requests(), Vec::<(String, String)>::new());
    assert_eq!(mock.requests().len(), 0);
    assert_eq!(mock.oauth_stats().grants, 0);
    assert!(
        session.egress_stats().allowed >= 1,
        "the CLI did reach the relay"
    );
}

// Given: the three launch shapes
// When: their child environment, destinations and CA are read
// Then: only the offline one carries the dummy credential; no live launch carries any token;
//       the official live launch passes on no CA file at all; the offline policy cannot reach
//       the refresh host; and the live one reaches exactly the two official host:port pairs
#[tokio::test(flavor = "multi_thread")]
async fn the_launch_shapes_do_not_mix() {
    let mock = Mock::start().await;
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let upstream = LoopbackUpstream::new(mock.addr, ca).unwrap();
    let expected = AccountId::digest("a@example.invalid", "org");

    let offline = AuthLaunch::Offline(upstream.clone());
    let official = AuthLaunch::Live(LiveProfile::new(
        dir.path().join("profile"),
        expected.clone(),
    ));
    let redirected = AuthLaunch::Live(
        LiveProfile::new(dir.path().join("profile"), expected).redirected_to(upstream),
    );
    let names = |launch: &AuthLaunch| -> Vec<String> {
        let mut names: Vec<String> = launch.child_env().into_iter().map(|(k, _)| k).collect();
        names.sort();
        names
    };
    assert_eq!(
        names(&offline),
        [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "HOME",
            "LANG",
            "NODE_EXTRA_CA_CERTS",
            "TMPDIR"
        ]
    );
    assert_eq!(names(&official), ["HOME", "LANG", "TMPDIR"]);
    assert_eq!(
        names(&redirected),
        ["HOME", "LANG", "NODE_EXTRA_CA_CERTS", "TMPDIR"]
    );
    assert!(!offline.is_live() && official.is_live() && redirected.is_live());

    assert!(offline.egress_policy().allows("api.anthropic.com", 443));
    assert!(!offline.egress_policy().allows("platform.claude.com", 443));
    for live in [&official, &redirected] {
        let policy = live.egress_policy();
        assert!(policy.allows("api.anthropic.com", 443));
        assert!(policy.allows("platform.claude.com", 443));
        assert!(!policy.allows("platform.claude.com", 80));
        assert!(!policy.allows("claude.ai", 443));
        assert!(!policy.allows("console.anthropic.com", 443));
        assert!(!policy.allows("api.anthropic.com.evil.example", 443));
    }
}

// ---- secrets and diagnostics ---------------------------------------------------------------

// Given: a profile with identifying synthetic secrets, refreshed during the run
// When: a normal turn has run
// Then: none of the tokens (old or rotated) appears in the argv or the environment of any
//       process of the tree, in a single frame the host received, in the host's kept stderr,
//       or anywhere in the run's own directory
#[tokio::test(flavor = "multi_thread")]
async fn no_token_appears_in_argv_environment_frames_stderr_or_the_run_copy() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    mock.enable_oauth(&profile.access, &profile.refresh);
    let mut launched = launch(&mock, &profile, profile.account()).await;
    let run_dir = launched._dir.path().to_path_buf();
    let session = session_of(&mut launched);
    let frames = run_turn(session, "t1", "hello").await;
    run_turn(session, "t2", "again").await;

    let mut secrets = mock.oauth_issued();
    secrets.extend([profile.access.clone(), profile.refresh.clone()]);
    assert!(secrets.len() >= 4);
    assert_eq!(count_in_tree(session, &secrets), Vec::<String>::new());
    let frame_text = format!("{frames:?}");
    for secret in &secrets {
        assert!(
            !frame_text.contains(secret.as_str()),
            "a frame holds {secret}"
        );
    }
    assert_eq!(session.stderr_tail_text(), "");
    let mut hits = Vec::new();
    for path in files_under(&run_dir) {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        hits.extend(
            secrets
                .iter()
                .filter(|s| text.contains(s.as_str()))
                .map(|s| format!("{} holds {s}", path.display())),
        );
    }
    assert_eq!(hits, Vec::<String>::new());
}

// Given: a service that revokes the access token (a 401 whose body carries an identifying
//        marker), and a Claude Code that is then killed from outside
// When: the failed turn and the dead child are reported
// Then: the turn failure carries the status and no text of the response, the fatal frame is the
//       closed `cli_exit` code with its fixed message, and the pipe's end holds no stderr
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_and_a_dead_child_report_closed_reasons_only() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    // The service no longer knows this access token, and refuses every refresh.
    mock.enable_oauth(&unique("revoked-access"), &unique("revoked-refresh"));
    let mut launched = launch(&mock, &profile, profile.account()).await;
    let session = session_of(&mut launched);
    session.send_turn("t1", "hello").await.unwrap();
    let frames = until(session, |f| matches!(f, BridgeFrame::TurnResult { .. })).await;
    let Some(BridgeFrame::TurnResult {
        is_error,
        api_error_status,
        error_text,
        ..
    }) = frames.last()
    else {
        unreachable!()
    };
    assert_eq!(
        (*is_error, *api_error_status, error_text.clone()),
        (true, None, None)
    );
    assert!(!format!("{frames:?}").contains(mock::REVOKED_MARKER));

    let claude = tree::tree(session.host_pid().unwrap())
        .into_iter()
        .find(|p| p.comm == "claude")
        .expect("the Claude Code process");
    let status = std::process::Command::new("kill")
        .args(["-9", &claude.pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let mut fatal = None;
    let end = loop {
        match tokio::time::timeout(WAIT, session.next_frame())
            .await
            .unwrap()
        {
            Ok(BridgeFrame::Fatal {
                code,
                message,
                detail,
            }) => fatal = Some((code, message, detail)),
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    assert_eq!(
        fatal,
        Some(("cli_exit".to_owned(), "Claude Code exited".to_owned(), None))
    );
    assert!(
        matches!(&end, BridgeError::Eof { stderr_tail } if stderr_tail.is_empty()),
        "{end}"
    );
}
