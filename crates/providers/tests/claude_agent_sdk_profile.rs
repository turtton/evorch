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
#[derive(Clone)]
struct Profile {
    dir: PathBuf,
    email: String,
    organization: String,
    account_uuid: String,
    organization_uuid: String,
    expired: bool,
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
            account_uuid: unique("account-uuid"),
            organization_uuid: unique("org-uuid"),
            expired,
            access: unique("synthetic-access"),
            refresh: unique("synthetic-refresh"),
        };
        profile.write_credentials(subscription, expired);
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

    fn account(&self) -> AccountId {
        AccountId::of_uuids(&self.account_uuid, &self.organization_uuid)
    }

    /// What the service answers for this credential family (`GET /api/oauth/profile`).
    fn service_profile(&self, extra_usage: Value) -> Value {
        json!({
            "account": {"uuid": self.account_uuid, "email": self.email, "full_name": "Synthetic", "display_name": "Synthetic", "created_at": "2024-01-01T00:00:00Z"},
            "organization": {"uuid": self.organization_uuid, "name": self.organization, "organization_type": "claude_max", "rate_limit_tier": "default_claude_max_5x", "has_extra_usage_enabled": extra_usage, "billing_type": "stripe_subscription", "subscription_created_at": "2024-01-01T00:00:00Z", "cc_onboarding_flags": {}}
        })
    }

    /// The service holds this profile, Extra Usage off.
    fn serve(&self, mock: &Mock) {
        mock.enable_oauth(&self.access, &self.refresh);
        if self.expired {
            mock.oauth_access_expired();
        }
        mock.oauth_profile(self.service_profile(json!(false)));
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
    launch_prepared(mock, profile, expected, |_| {}).await
}

/// Like [`launch`], after `prepare` had its say about the run's own config directory (what an
/// earlier run, or someone else, left there).
async fn launch_prepared(
    mock: &Mock,
    profile: &Profile,
    expected: AccountId,
    prepare: impl FnOnce(&Path),
) -> Launch {
    let dir = private_dir();
    let run_config = dir.path().join("session").join("config");
    std::fs::create_dir_all(&run_config).unwrap();
    private(&dir.path().join("session"), 0o700);
    private(&run_config, 0o700);
    prepare(&run_config);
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
    profile.serve(&mock);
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
    // The CLI's own record of the service's answer for the credential it used.
    let record: Value =
        serde_json::from_slice(&std::fs::read(run_dir.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(record["oauthAccount"]["accountUuid"], profile.account_uuid);
    // The CLI asked the service who owns the credential it sends, with that very credential.
    let lookups = mock.profile_bearers();
    assert!(!lookups.is_empty());
    assert!(
        lookups.last() == Some(&Some(oauth.access.clone())),
        "the last lookup carried the credential that inference used: {lookups:?}"
    );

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
    profile.serve(&mock);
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

// Given: a profile that three runs use, one of them continuing through everything below
// When: a run is retired (the host's kill-first retirement, confirmed), another dies abnormally
//       (its process group is killed from outside and the death is observed on the pipe), and a
//       third run's directory is deleted after its retirement
// Then: after each of the three the profile's credential file is still there, byte for byte, the
//       tree of the ended run is gone, and the adjacent run on the same profile still infers
#[tokio::test(flavor = "multi_thread")]
async fn the_profile_outlives_a_run_end_a_crash_and_a_thread_deletion() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let before = std::fs::read(profile.dir.join(".credentials.json")).unwrap();
    let still_there = |when: &str| {
        assert_eq!(
            std::fs::read(profile.dir.join(".credentials.json")).unwrap(),
            before,
            "{when}: the credential file changed or is gone"
        );
        assert_eq!(
            std::fs::read_dir(&profile.dir).unwrap().count(),
            1,
            "{when}: the store holds the credential file only (or its lock while one is taken)"
        );
    };
    let mut adjacent = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut adjacent), "a1", "hello").await;
    let mut inferred = 1;
    assert_eq!(mock.requests().len(), inferred);

    // Run end: the host retires the session and the retirement is confirmed.
    let mut ended = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut ended), "t1", "hello").await;
    inferred += 1;
    let retired = session_of(&mut ended).retire().await;
    assert!(retired.is_ok(), "retirement was not confirmed: {retired:?}");
    still_there("after a run end");

    // Abnormal exit: the group is killed from outside while the session is live; the host
    // observes the end on the pipe and the ledger reaps what is left.
    let mut crashed = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut crashed), "t1", "hello").await;
    inferred += 1;
    let pid = session_of(&mut crashed).host_pid().unwrap();
    session_of(&mut crashed).kill_handle().kill().unwrap();
    let end = loop {
        match tokio::time::timeout(WAIT, session_of(&mut crashed).next_frame())
            .await
            .expect("the death of the group was not observed")
        {
            Ok(_) => {}
            Err(error) => break error,
        }
    };
    assert!(matches!(end, BridgeError::Eof { .. }), "{end}");
    session_of(&mut crashed)
        .kill()
        .await
        .expect("the guard confirmed the reap");
    let stats = crashed.ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true)
    );
    assert!(
        tree::tree(pid).is_empty(),
        "a process of the crashed run is left"
    );
    still_there("after an abnormal exit");

    // Thread deletion: the run is retired and its whole directory goes.
    let mut deleted = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut deleted), "t1", "hello").await;
    inferred += 1;
    session_of(&mut deleted).retire().await.expect("retired");
    let run_root = deleted._dir.path().to_path_buf();
    std::fs::remove_dir_all(&run_root).unwrap();
    assert!(!run_root.exists());
    still_there("after a thread deletion");

    // The adjacent run lived through all of it, and so does a run that starts afterwards.
    let frames = run_turn(session_of(&mut adjacent), "a2", "still there?").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    let mut after = launch(&mock, &profile, profile.account()).await;
    let frames = run_turn(session_of(&mut after), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    assert_eq!(mock.requests().len(), inferred + 2);
    assert_eq!(mock.oauth_stats().unauthorized_messages, 0);
    still_there("at the end");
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
    healthy.serve(&mock);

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
    assert_eq!(mock.requests().len(), 2, "only the healthy run inferred");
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

// Given: two runs on one profile, whose access token then expires, and a service that
//        refuses the refresh token for good (invalid_grant)
// When: a third run starts from the profile, and the first run takes its next turn
// Then: both are explicit errors that sent no Messages request (the starting run a typed
//       refusal, the running one a failed turn), the CLI has emptied the shared refresh token
//       (the service declared it dead), and a run of another profile is not touched. This
//       is the limit of the narrow surface: one dead refresh token is shared by all runs of its
//       profile, and only a new login of that profile repairs it.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_refresh_token_is_explicit_for_every_run_of_that_profile_only() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let mut running = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut running), "a1", "hello").await;
    assert_eq!(mock.requests().len(), 1);

    profile.write_credentials("max", true);
    mock.oauth_access_expired();
    mock.oauth_refuse_all();
    let starting = launch(&mock, &profile, profile.account()).await;
    assert_eq!(
        refusal_of(&starting),
        AuthRefusal::NotPlanLogin(AuthKind::NoUsableLogin)
    );
    assert_eq!(profile.credentials()["claudeAiOauth"]["refreshToken"], "");
    assert_eq!(starting.ledger.child_stats().unconfirmed, 0);

    let session = session_of(&mut running);
    session.send_turn("a2", "hello again").await.unwrap();
    let frames = until(session, |f| matches!(f, BridgeFrame::TurnResult { .. })).await;
    assert!(
        matches!(
            frames.last(),
            Some(BridgeFrame::TurnResult { is_error: true, .. })
        ),
        "{frames:#?}"
    );
    assert_eq!(
        mock.requests().len(),
        1,
        "nothing was sent after the refusal"
    );

    // Another profile (another service family) is not involved.
    let other_mock = Mock::start().await;
    let other_root = private_dir();
    let other = Profile::create(other_root.path(), "max", false);
    other.serve(&other_mock);
    let mut unrelated = launch(&other_mock, &other, other.account()).await;
    let frames = run_turn(session_of(&mut unrelated), "u1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
}

// Given: two runs on one profile, whose access token then expires, and a token endpoint that
//        is unavailable (503), not refusing the token
// When: a third run starts, the endpoint recovers, and the first run takes its next turn
// Then: the shared refresh token is never touched by the failure, and after the recovery the
//       running run and a new run both infer with a rotated token (no stale token is posted)
#[tokio::test(flavor = "multi_thread")]
async fn a_transient_refresh_failure_leaves_the_profile_usable() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let mut running = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut running), "a1", "hello").await;

    profile.write_credentials("max", true);
    mock.oauth_access_expired();
    mock.oauth_transient_failure();
    let starting = launch(&mock, &profile, profile.account()).await;
    assert_eq!(refusal_of(&starting), AuthRefusal::AccountNotProven);
    assert!(mock.refresh_posts() >= 1, "the refresh was tried");
    assert_eq!(
        profile.credentials()["claudeAiOauth"]["refreshToken"],
        profile.refresh.as_str(),
        "a transient failure must not empty the shared refresh token"
    );
    assert_eq!(mock.requests().len(), 1);

    mock.oauth_recover();
    let frames = run_turn(session_of(&mut running), "a2", "hello again").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    let mut fresh = launch(&mock, &profile, profile.account()).await;
    let frames = run_turn(session_of(&mut fresh), "f1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    let stats = mock.oauth_stats();
    assert_eq!(
        (stats.refused_refresh_tokens, stats.unauthorized_messages),
        (0, 0)
    );
    assert_eq!(mock.requests().len(), 3);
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
        profile.serve(&mock);
        let bound = profile.account();
        // The service knows this credential as another account, while everything the user's
        // disk shows (the credential file, the profile directory) is unchanged: what is shown
        // and what the bearer belongs to differ.
        let again = Profile {
            email: format!("{}@example.invalid", unique("another")),
            account_uuid: unique("another-account-uuid"),
            ..profile.clone()
        };
        mock.oauth_profile(again.service_profile(json!(false)));
        let launched = launch(&mock, &profile, bound).await;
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
        let message = launched_message(&launched);
        assert!(
            !message.contains(&again.email) && !message.contains(&again.account_uuid),
            "the refusal names no account"
        );
        assert!(
            !mock.profile_bearers().is_empty(),
            "the service was asked about the credential, expired={expired}"
        );
    }
}

// Given: a credential the service shows with Extra Usage (paid overflow) enabled, one for
//        which the service shows nothing at all, and a stale local account record planted in the
//        run's directory (also as a link to a file of the host)
// When: the launch is started
// Then: Extra Usage on is refused as such; no answer from the service is "not shown", also with
//       a planted record that claims the bound account (it is removed, not believed); the planted
//       link's target is untouched; each sent no Messages request
#[tokio::test(flavor = "multi_thread")]
async fn overflow_or_an_unproven_account_is_refused_before_any_input() {
    let planted = |bound: &Profile| {
        json!({"oauthAccount": {
            "accountUuid": bound.account_uuid,
            "organizationUuid": bound.organization_uuid,
            "hasExtraUsageEnabled": false,
            "profileFetchedAt": 4_000_000_000_000_u64,
        }})
    };
    // Extra Usage on.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    mock.enable_oauth(&profile.access, &profile.refresh);
    mock.oauth_profile(profile.service_profile(json!(true)));
    let launched = launch(&mock, &profile, profile.account()).await;
    assert_eq!(refusal_of(&launched), AuthRefusal::ExtraUsageNotExcluded);
    assert_eq!(mock.requests().len(), 0);
    assert_eq!(launched.ledger.child_stats().unconfirmed, 0);

    // No answer from the service, and a planted record that says everything is fine.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    mock.enable_oauth(&profile.access, &profile.refresh);
    let record = planted(&profile);
    let launched = launch_prepared(&mock, &profile, profile.account(), |config| {
        std::fs::write(config.join(".claude.json"), record.to_string()).unwrap();
    })
    .await;
    assert_eq!(refusal_of(&launched), AuthRefusal::AccountNotProven);
    assert_eq!(mock.requests().len(), 0);

    // The service names another account; the planted record names the bound one.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let other = Profile {
        account_uuid: unique("other-uuid"),
        ..profile.clone()
    };
    mock.oauth_profile(other.service_profile(json!(false)));
    let record = planted(&profile);
    let launched = launch_prepared(&mock, &profile, profile.account(), |config| {
        std::fs::write(config.join(".claude.json"), record.to_string()).unwrap();
    })
    .await;
    assert_eq!(refusal_of(&launched), AuthRefusal::AccountMismatch);
    assert_eq!(mock.requests().len(), 0);

    // A link in the run's directory at the record's name is removed, not followed.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let host_file = root.path().join("host-file");
    std::fs::write(&host_file, "do not touch").unwrap();
    let launched = launch_prepared(&mock, &profile, profile.account(), |config| {
        std::os::unix::fs::symlink(&host_file, config.join(".claude.json")).unwrap();
    })
    .await;
    assert!(
        launched.session.is_ok(),
        "{:?}",
        launched.session.as_ref().err()
    );
    assert_eq!(std::fs::read_to_string(&host_file).unwrap(), "do not touch");
    let record = run_config(&launched).join(".claude.json");
    assert!(
        std::fs::symlink_metadata(&record).is_ok_and(|meta| meta.is_file()),
        "the CLI wrote its own record in place of the link"
    );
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
        profile.serve(&mock);
        let launched = launch(&mock, &profile, profile.account()).await;
        assert_eq!(
            refusal_of(&launched),
            AuthRefusal::NotPlanLogin(kind),
            "{label}"
        );
        assert_eq!(mock.requests().len(), 0, "{label}");
    }
}

type Case = (&'static str, fn(&mut Profile), ProfileProblem);

// Given: a profile that cannot be used (no credential file, no account record, a profile
//        directory open to others, a credential file that is a symlink)
// When: the launch is started
// Then: each is its own typed refusal, before any process or relay exists: nothing was spawned
#[tokio::test(flavor = "multi_thread")]
async fn an_unusable_profile_refuses_before_anything_starts() {
    let cases: [Case; 5] = [
        (
            "a foreign file in the store",
            |p| {
                std::fs::write(p.dir.join(".claude.json"), "{}").unwrap();
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "an ancestor others can replace",
            |p| {
                // The profile moves under a directory that anyone may rename entries in.
                let outer = p.dir.parent().unwrap().join("outer");
                std::fs::create_dir(&outer).unwrap();
                private(&outer, 0o777);
                std::fs::rename(&p.dir, outer.join("profile")).unwrap();
                p.dir = outer.join("profile");
            },
            ProfileProblem::UntrustedAncestor,
        ),
        (
            "no credentials",
            |p| std::fs::remove_file(p.dir.join(".credentials.json")).unwrap(),
            ProfileProblem::CredentialsMissing,
        ),
        (
            "open directory",
            |p| private(&p.dir, 0o755),
            ProfileProblem::DirectoryNotPrivate,
        ),
        (
            "symlinked credentials",
            |p| {
                let target = p.dir.parent().unwrap().join("elsewhere");
                std::fs::rename(p.dir.join(".credentials.json"), &target).unwrap();
                std::os::unix::fs::symlink(&target, p.dir.join(".credentials.json")).unwrap();
            },
            ProfileProblem::CredentialsNotPrivate,
        ),
    ];
    for (label, damage, expected) in cases {
        let mock = Mock::start().await;
        let root = private_dir();
        let mut profile = Profile::create(root.path(), "max", false);
        damage(&mut profile);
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
    profile.serve(&mock);
    let session_id = uuid::Uuid::new_v4().to_string();
    let transcripts = private_dir();
    let config_dir = transcripts.path().join("copy");
    let bound = profile.account();

    let start = |expected: AccountId, resume: bool, first: bool| {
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
            // A seed is a new session that is handed the saved history; a resume continues the
            // session of the copy.
            config.session_id = if resume || first {
                session_id
            } else {
                uuid::Uuid::new_v4().to_string()
            };
            config.resume = resume;
            config.config_dir = Some(config_dir);
            (BridgeSession::start(config).await, dir)
        }
    };

    let (first, _keep) = start(bound.clone(), false, true).await;
    let mut first = first.unwrap_or_else(|e| panic!("{e}"));
    run_turn(&mut first, "t1", "remember the number 7").await;
    first.kill().await.unwrap();
    assert_eq!(mock.requests().len(), 1);

    let (resumed, _keep2) = start(bound, true, false).await;
    let mut resumed = resumed.unwrap_or_else(|e| panic!("the matching resume must start: {e}"));
    run_turn(&mut resumed, "t2", "and now?").await;
    assert_eq!(mock.requests().len(), 2);
    resumed.kill().await.unwrap();

    let other = AccountId::of_uuids("someone-else", "other");
    let (refused, _keep3) = start(other, true, false).await;
    assert!(
        matches!(
            refused,
            Err(BridgeError::Auth(AuthRefusal::AccountMismatch))
        ),
        "{:?}",
        refused.err().map(|e| e.to_string())
    );
    assert_eq!(mock.requests().len(), 2, "the refused resume sent nothing");

    // The saved binding names the account, but the service now shows the credential as
    // another one (the profile was signed in again; nothing on the user's disk says so).
    // A resume and a seed (a new session that is handed the saved history) are both refused
    // before any input, and the refusal names neither account.
    let again = Profile {
        account_uuid: unique("signed-in-again-uuid"),
        ..profile.clone()
    };
    mock.oauth_profile(again.service_profile(json!(false)));
    for resume in [true, false] {
        let (refused, _keep) = start(profile.account(), resume, false).await;
        let refused = refused
            .err()
            .expect("a credential of another account is refused");
        assert!(
            matches!(refused, BridgeError::Auth(AuthRefusal::AccountMismatch)),
            "resume={resume}: {refused}"
        );
        assert!(!refused.to_string().contains(&again.account_uuid));
        assert_eq!(
            mock.requests().len(),
            2,
            "resume={resume}: nothing was sent"
        );
    }
}

// ---- egress and TLS -------------------------------------------------------------------------

// Given: a stand-in whose certificate is valid for another name only
// When: an expired profile is launched (the refresh must reach platform.claude.com, the
//       account lookup and inference api.anthropic.com)
// Then: the TLS handshake fails in the CLI for both hosts: the stand-in served no request at
//       all, no token was granted, no Messages request exists, and the launch is the typed
//       "account not shown" refusal
#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_for_another_name_is_not_accepted() {
    let mock = Mock::start_for_names(vec!["not-the-official-host.example".to_owned()]).await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    profile.serve(&mock);
    let launched = launch(&mock, &profile, profile.account()).await;
    assert_eq!(refusal_of(&launched), AuthRefusal::AccountNotProven);
    assert_eq!(mock.seen_requests(), Vec::<(String, String)>::new());
    assert_eq!(mock.requests().len(), 0);
    assert_eq!(mock.oauth_stats().grants, 0);
    assert_eq!(mock.refresh_posts(), 0);
}

// Given: a stand-in whose certificate is valid for exactly one of the two official names
// When: an expired profile is launched, once for each name
// Then: a hostname mismatch is refused for each host independently. With only the inference
//       host valid, the refresh never reaches the service (no grant, no lookup of the account
//       with a fresh token, no Messages request); with only the refresh host valid, the
//       refresh succeeds and the account lookup and inference still fail. Neither launch is
//       accepted and neither sent a Messages request.
#[tokio::test(flavor = "multi_thread")]
async fn each_official_host_is_checked_for_its_own_name() {
    for (valid, refresh_reaches_service) in
        [("api.anthropic.com", false), ("platform.claude.com", true)]
    {
        let mock = Mock::start_for_names(vec![valid.to_owned()]).await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", true);
        profile.serve(&mock);
        let launched = launch(&mock, &profile, profile.account()).await;
        assert_eq!(
            refusal_of(&launched),
            AuthRefusal::AccountNotProven,
            "valid for {valid} only"
        );
        assert_eq!(mock.requests().len(), 0, "valid for {valid} only");
        assert_eq!(
            mock.oauth_stats().grants,
            u64::from(refresh_reaches_service),
            "valid for {valid} only"
        );
        let hosts: std::collections::BTreeSet<String> = mock
            .seen_requests()
            .into_iter()
            .map(|(host, _)| host)
            .collect();
        assert!(
            hosts.iter().all(|host| host == valid),
            "only the host with a matching certificate served a request: {hosts:?}"
        );
    }
}

// Given: a live launch whose relay cannot be created (a work directory path longer than a
//        Unix socket path)
// When: the launch is started
// Then: it is refused with a spawn error, nothing was spawned, nothing reached the stand-in,
//       and no relay socket was left behind; there is no way around the relay
#[tokio::test(flavor = "multi_thread")]
async fn a_live_launch_without_its_relay_is_refused_and_spawns_nothing() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let ledger = SpawnLedger::new();
    let work_dir = dir.path().join("s".repeat(120));
    let live = LiveProfile::new(profile.dir.clone(), profile.account())
        .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
    let config = BridgeConfig::live(
        bundle(),
        work_dir.clone(),
        "claude-sonnet-4-6".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        ledger.clone(),
        live,
    );
    let Err(error) = BridgeSession::start(config).await else {
        panic!("a live launch must not start without its relay");
    };
    assert!(matches!(error, BridgeError::Spawn(_)), "{error}");
    assert_eq!(ledger.child_stats().registered, 0);
    assert!(mock.requests().is_empty() && mock.other_paths().is_empty());
    assert_eq!(mock.profile_bearers().len(), 0);
    assert!(!work_dir.join("relay/e.sock").exists());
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
    let expected = AccountId::of_uuids("a", "org");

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
    profile.serve(&mock);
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
    // The credential passes the account check at the start; then the service revokes it for
    // Messages (a 401 whose body carries an identifying marker).
    profile.serve(&mock);
    let mut launched = launch(&mock, &profile, profile.account()).await;
    let session = session_of(&mut launched);
    mock.oauth_revoke_messages();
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
        (true, Some(401), None)
    );
    assert!(!format!("{frames:?}").contains(mock::REVOKED_MARKER));
    assert!(
        mock.oauth_stats().unauthorized_messages >= 1,
        "the 401 happened"
    );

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
    // Every place a failure is shown from: the error's text, the kept stderr, the frames.
    let shown = format!(
        "{end} {end:?} {} {frames:?} {fatal:?}",
        session.stderr_tail_text()
    );
    for secret in [
        mock::REVOKED_MARKER,
        profile.access.as_str(),
        profile.refresh.as_str(),
    ] {
        assert!(!shown.contains(secret), "a diagnostic shows {secret}");
    }
}
