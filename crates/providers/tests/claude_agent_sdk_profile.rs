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
    ToolContent,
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
    Spec::new(mock, profile, expected).launch().await
}

/// Like [`launch`], after `prepare` had its say about the run's own config directory (what an
/// earlier run, or someone else, left there).
async fn launch_prepared(
    mock: &Mock,
    profile: &Profile,
    expected: AccountId,
    prepare: impl FnOnce(&Path),
) -> Launch {
    Spec::new(mock, profile, expected)
        .prepared(prepare)
        .launch()
        .await
}
/// What runs on the run directory before the launch.
type PrepareHook<'a> = Box<dyn FnOnce(&Path) + 'a>;

/// Everything a live launch of these tests can vary.
struct Spec<'a> {
    mock: &'a Mock,
    profile: &'a Profile,
    expected: AccountId,
    ledger: SpawnLedger,
    bundle: Option<BridgeBundle>,
    bwrap: Option<PathBuf>,
    session_id: Option<String>,
    resume: bool,
    config_dir: Option<PathBuf>,
    prepare: Option<PrepareHook<'a>>,
    dir: Option<tempfile::TempDir>,
}

impl<'a> Spec<'a> {
    fn new(mock: &'a Mock, profile: &'a Profile, expected: AccountId) -> Self {
        Self {
            mock,
            profile,
            expected,
            ledger: SpawnLedger::new(),
            bundle: None,
            bwrap: None,
            session_id: None,
            resume: false,
            config_dir: None,
            prepare: None,
            dir: None,
        }
    }

    fn ledger(mut self, ledger: &SpawnLedger) -> Self {
        self.ledger = ledger.clone();
        self
    }

    fn bundle(mut self, bundle: BridgeBundle) -> Self {
        self.bundle = Some(bundle);
        self
    }

    fn bwrap(mut self, program: PathBuf) -> Self {
        self.bwrap = Some(program);
        self
    }

    fn session(mut self, id: &str, resume: bool, config_dir: &Path) -> Self {
        self.session_id = Some(id.to_owned());
        self.resume = resume;
        self.config_dir = Some(config_dir.to_path_buf());
        self
    }

    /// The run's own directory, made by the test (so that it can find the run's processes).
    fn in_dir(mut self, dir: tempfile::TempDir) -> Self {
        self.dir = Some(dir);
        self
    }

    fn prepared(mut self, prepare: impl FnOnce(&Path) + 'a) -> Self {
        self.prepare = Some(Box::new(prepare));
        self
    }

    async fn launch(mut self) -> Launch {
        let dir = self.dir.take().unwrap_or_else(private_dir);
        let run_config = self
            .config_dir
            .clone()
            .unwrap_or_else(|| dir.path().join("session").join("config"));
        std::fs::create_dir_all(dir.path().join("session")).unwrap();
        std::fs::create_dir_all(&run_config).unwrap();
        private(&dir.path().join("session"), 0o700);
        private(&run_config, 0o700);
        if let Some(prepare) = self.prepare {
            prepare(&run_config);
        }
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, &self.mock.ca_pem).unwrap();
        let live = LiveProfile::new(self.profile.dir.clone(), self.expected)
            .redirected_to(LoopbackUpstream::new(self.mock.addr, ca).unwrap());
        let mut config = BridgeConfig::live(
            self.bundle.unwrap_or_else(bundle),
            dir.path().join("session"),
            "claude-sonnet-4-6".to_owned(),
            "Offline test.".to_owned(),
            catalog(),
            self.ledger.clone(),
            live,
        );
        config.bwrap_program = self.bwrap;
        if let Some(id) = self.session_id {
            config.session_id = id;
        }
        config.resume = self.resume;
        config.config_dir = self.config_dir;
        Launch {
            session: BridgeSession::start(config).await,
            ledger: self.ledger,
            _dir: dir,
        }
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

/// What a scan of a directory tree saw: how many entries of each kind, and which files (by
/// path below the root) hold one of the secrets. A symlink is never followed: it is counted,
/// and the text of its target is looked at.
#[derive(Debug, Default, PartialEq, Eq)]
struct Scan {
    files: usize,
    symlinks: usize,
    directories: usize,
    others: usize,
    fixtures: usize,
    hits: Vec<String>,
}

/// Reads every entry below `root` for `secrets`. Anything that cannot be listed, typed or read
/// is an error, never a skipped entry: a scan that could not see a part of the tree proves
/// nothing about it. `fixtures` are files of the test's own apparatus (named exactly), which are
/// counted and left out.
fn scan_tree(root: &Path, secrets: &[String], fixtures: &[PathBuf]) -> Result<Scan, String> {
    let mut scan = Scan::default();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let listing = std::fs::read_dir(&dir)
            .map_err(|e| format!("cannot list {}: {:?}", dir.display(), e.kind()))?;
        for entry in listing {
            let entry = entry.map_err(|e| {
                format!("cannot read an entry of {}: {:?}", dir.display(), e.kind())
            })?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| format!("cannot type {}: {:?}", path.display(), e.kind()))?;
            let text = if kind.is_symlink() {
                scan.symlinks += 1;
                let target = std::fs::read_link(&path)
                    .map_err(|e| format!("cannot read link {}: {:?}", path.display(), e.kind()))?;
                target.to_string_lossy().into_owned()
            } else if kind.is_dir() {
                scan.directories += 1;
                pending.push(path);
                continue;
            } else if kind.is_file() {
                if fixtures.contains(&path) {
                    scan.fixtures += 1;
                    continue;
                }
                scan.files += 1;
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("cannot read {}: {:?}", path.display(), e.kind()))?;
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                scan.others += 1;
                continue;
            };
            if secrets.iter().any(|secret| text.contains(secret.as_str())) {
                let below = path.strip_prefix(root).unwrap_or(&path);
                scan.hits.push(below.display().to_string());
            }
        }
    }
    scan.hits.sort();
    Ok(scan)
}

/// Every entry below `dir`, of any type (a link is listed and not followed, a directory is
/// listed and entered). Any failure to see part of the tree is a failure of the test.
fn entries_under(dir: &Path) -> Vec<(PathBuf, std::fs::FileType)> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in
            std::fs::read_dir(&next).unwrap_or_else(|e| panic!("list {}: {e}", next.display()))
        {
            let entry = entry.unwrap_or_else(|e| panic!("entry of {}: {e}", next.display()));
            let kind = entry
                .file_type()
                .unwrap_or_else(|e| panic!("type of {}: {e}", entry.path().display()));
            if kind.is_dir() {
                pending.push(entry.path());
            }
            found.push((entry.path(), kind));
        }
    }
    found
}

/// Returns once the file system's clock is past the last change of the credential file, so that
/// a rewrite in place that follows carries a newer ctime and mtime. Nothing is waited for by
/// time: a probe file in the directory above the store is written until its own timestamps
/// are newer.
fn after_the_clock_moved(store: &Path) {
    use std::os::unix::fs::MetadataExt;
    let stamp = |meta: &std::fs::Metadata| {
        let ctime = (meta.ctime(), meta.ctime_nsec());
        let mtime = (meta.mtime(), meta.mtime_nsec());
        ctime.max(mtime)
    };
    let last = stamp(&std::fs::metadata(store.join(".credentials.json")).unwrap());
    let probe = store.parent().unwrap().join("clock-probe");
    loop {
        std::fs::write(&probe, b"tick").unwrap();
        if stamp(&std::fs::metadata(&probe).unwrap()) > last {
            return;
        }
        std::thread::yield_now();
    }
}

fn run_config(launched: &Launch) -> PathBuf {
    launched._dir.path().join("session").join("config")
}

/// The directory of the run (what the tee entry's files are relative to is its `config`).
fn run_root(launched: &Launch) -> PathBuf {
    launched._dir.path().join("session")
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
    // An entry of that name is a leak whatever its type (a link to the store, a directory).
    let leaked: Vec<PathBuf> = entries_under(&run_dir)
        .into_iter()
        .filter(|(path, kind)| {
            path.file_name().is_some_and(|n| n == ".credentials.json")
                || (kind.is_file()
                    && std::fs::read(path).is_ok_and(|bytes| {
                        let text = String::from_utf8_lossy(&bytes);
                        [&old_access, &old_refresh, &oauth.access, &oauth.refresh]
                            .iter()
                            .any(|token| text.contains(token.as_str()))
                    }))
        })
        .map(|(path, _)| path)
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

// Given: a run of a profile (with its own transcript copy) and then the profile's access token
//        expiring, the service refusing the refresh token for good (invalid_grant), and a run of
//        another profile
// When: a new run starts from the profile, the first run is handed its next input, the first
//       run is resumed before and after the profile was signed in again as the same account
// Then: the new run is the typed refusal and sent nothing; the first run's input is refused at
//       the send itself (not by a failed turn that was waited for), also as no request left;
//       the resume is refused while the token is dead; after the new login it is checked again
//       and goes on with its own history; the other profile is never touched. This is the
//       limit of the narrow surface (Q2): one dead refresh token is shared by all runs of its
//       profile, and only a new login of that profile repairs it
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_refresh_token_is_explicit_for_every_run_of_that_profile_only() {
    let mock = Mock::start().await;
    let root = private_dir();
    let mut profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let copy = private_dir();
    let (config, session_id) = (copy.path().join("copy"), uuid::Uuid::new_v4().to_string());
    let mut running = Spec::new(&mock, &profile, profile.account())
        .session(&session_id, false, &config)
        .launch()
        .await;
    run_turn(session_of(&mut running), "a1", "remember 7").await;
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

    let refused = session_of(&mut running)
        .send_turn("a2", "hello again")
        .await;
    assert!(
        matches!(
            refused,
            Err(BridgeError::Auth(AuthRefusal::CredentialGenerationChanged))
        ),
        "{refused:?}"
    );
    assert_eq!(
        mock.requests().len(),
        1,
        "nothing was sent after the refusal"
    );

    let early = Spec::new(&mock, &profile, profile.account())
        .session(&session_id, true, &config)
        .launch()
        .await;
    assert_eq!(
        refusal_of(&early),
        AuthRefusal::NotPlanLogin(AuthKind::NoUsableLogin)
    );
    assert_eq!(mock.requests().len(), 1, "no resume input was sent");

    // Another profile (another service family) is not involved.
    let other_mock = Mock::start().await;
    let other_root = private_dir();
    let other = Profile::create(other_root.path(), "max", false);
    other.serve(&other_mock);
    let mut unrelated = launch(&other_mock, &other, other.account()).await;
    let frames = run_turn(session_of(&mut unrelated), "u1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));

    // The same account signs in again with new tokens: the resume is checked again and goes on.
    profile.access = unique("synthetic-access");
    profile.refresh = unique("synthetic-refresh");
    profile.expired = false;
    profile.write_credentials("max", false);
    profile.serve(&mock);
    let mut resumed = Spec::new(&mock, &profile, profile.account())
        .session(&session_id, true, &config)
        .launch()
        .await;
    let frames = run_turn(session_of(&mut resumed), "a3", "and now?").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(mock.requests().len(), 2);
}

// Given: a run of a profile (with its own transcript copy), then its access token expiring and
//        a token endpoint that is unavailable (503), not refusing the token
// When: a new run starts, the endpoint recovers, the old run is handed its next input, and the
//       old run is resumed from its own copy
// Then: the new run is refused (the account cannot be shown) and the shared refresh token is never
//       touched by the failure; after the recovery the old session's direct send is refused (its
//       credential file was changed), nothing was sent; the resume is checked again, refreshes
//       with a rotated token (no stale token is posted) and goes on; a new run starts too
#[tokio::test(flavor = "multi_thread")]
async fn a_transient_refresh_failure_leaves_the_profile_usable() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let copy = private_dir();
    let (config, session_id) = (copy.path().join("copy"), uuid::Uuid::new_v4().to_string());
    let mut running = Spec::new(&mock, &profile, profile.account())
        .session(&session_id, false, &config)
        .launch()
        .await;
    run_turn(session_of(&mut running), "a1", "remember 7").await;
    assert_eq!(mock.requests().len(), 1);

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
    let refused = session_of(&mut running)
        .send_turn("a2", "hello again")
        .await;
    assert!(
        matches!(
            refused,
            Err(BridgeError::Auth(AuthRefusal::CredentialGenerationChanged))
        ),
        "the old session is not written to after the credential changed: {refused:?}"
    );
    assert_eq!(
        mock.requests().len(),
        1,
        "nothing was sent by the old session"
    );

    let mut resumed = Spec::new(&mock, &profile, profile.account())
        .session(&session_id, true, &config)
        .launch()
        .await;
    let frames = run_turn(session_of(&mut resumed), "a3", "and now?").await;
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
    let cases: [Case; 14] = [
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
            "a link in the path of the store",
            |p| {
                let link = p.dir.parent().unwrap().join("link");
                std::os::unix::fs::symlink(&p.dir, &link).unwrap();
                p.dir = link;
            },
            ProfileProblem::PathNotPlain,
        ),
        (
            "a hard link of the credential file",
            |p| {
                std::fs::hard_link(
                    p.dir.join(".credentials.json"),
                    p.dir.parent().unwrap().join("linked"),
                )
                .unwrap();
            },
            ProfileProblem::CredentialsNotPrivate,
        ),
        (
            "a temporary name that is not a name of the CLI",
            |p| {
                let temp = p.dir.join(".credentials.json.tmp.zzzzzzzz");
                std::fs::write(&temp, "{}").unwrap();
                private(&temp, 0o600);
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "a backup copy of the credential file",
            |p| {
                let copy = p.dir.join(".credentials.json.bak");
                std::fs::copy(p.dir.join(".credentials.json"), &copy).unwrap();
                private(&copy, 0o600);
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "a lock that is a file",
            |p| {
                std::fs::write(p.dir.join(".oauth_refresh.lock"), "x").unwrap();
                private(&p.dir.join(".oauth_refresh.lock"), 0o644);
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "a file inside the lock directory",
            |p| {
                let lock = p.dir.join(".oauth_refresh.lock");
                std::fs::create_dir(&lock).unwrap();
                private(&lock, 0o755);
                std::fs::write(lock.join("anything"), "x").unwrap();
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "an owner file others can write",
            |p| {
                let owner = p.dir.join(".oauth_refresh.lock.owner");
                std::fs::write(&owner, "x").unwrap();
                private(&owner, 0o666);
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "a FIFO where the owner file goes",
            |p| {
                let status = std::process::Command::new("mkfifo")
                    .arg(p.dir.join(".oauth_refresh.lock.owner"))
                    .status()
                    .expect("mkfifo");
                assert!(status.success());
            },
            ProfileProblem::ForeignContent,
        ),
        (
            "a directory inside the store",
            |p| {
                std::fs::create_dir(p.dir.join("nested")).unwrap();
            },
            ProfileProblem::ForeignContent,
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
    let scan = scan_tree(&run_dir, &secrets, &[]).expect("the run directory is scanned whole");
    assert!(scan.files >= 1, "the scan read no file: {scan:?}");
    assert_eq!(scan.hits, Vec::<String>::new());
}

/// The places a failure could leave a secret in, all read in full after a stop: the run's own
/// directory (what the CLI keeps there, its transcript included), the profile's store (where a
/// token may be only in the credential file itself), and the raw bytes of the pipe in both
/// directions (what the bridge wrote, with every field, not the frames the host decoded).
struct Places<'a> {
    run_dir: &'a Path,
    store: &'a Path,
    ipc_out: Vec<u8>,
    ipc_in: Vec<u8>,
    fixtures: Vec<PathBuf>,
}

/// The classification and the counts of what a stop left behind, for the secrets of the
/// profile. Only credentials count as a finding: the service's error text, which the CLI
/// writes into its own transcript copy, is recorded apart.
#[derive(Debug, PartialEq, Eq)]
struct Findings {
    /// Files of the run directory holding a token, and the number of files read, links seen.
    run_hits: Vec<String>,
    run_read: usize,
    run_links: usize,
    /// Files of the profile's store holding a token (only the credential file may).
    store_hits: Vec<String>,
    store_read: usize,
    /// Pipe bytes holding a token or the error text of the service.
    ipc_hits: usize,
    ipc_bytes: usize,
}

fn findings(places: &Places<'_>, tokens: &[String], error_text: &str) -> Findings {
    let run = scan_tree(places.run_dir, tokens, &places.fixtures)
        .expect("the run directory is scanned whole");
    let store = scan_tree(places.store, tokens, &[]).expect("the store is scanned whole");
    let mut ipc_hits = 0;
    for bytes in [&places.ipc_out, &places.ipc_in] {
        ipc_hits += tokens
            .iter()
            .map(String::as_str)
            .chain([error_text])
            .filter(|needle| contains(bytes, needle))
            .count();
    }
    Findings {
        run_hits: run.hits,
        run_read: run.files,
        run_links: run.symlinks,
        store_hits: store.hits,
        store_read: store.files,
        ipc_hits,
        ipc_bytes: places.ipc_out.len() + places.ipc_in.len(),
    }
}

// Given: a service that revokes the access token (a 401 whose body carries an identifying
//        marker), and a Claude Code that is then killed from outside; the pipe's raw bytes are
//        kept by a tee in a fixture file of the run
// When: the failed turn and the dead child are reported
// Then: the turn failure carries the status and no text of the response, the fatal frame is the
//       closed `cli_exit` code with its fixed message, and the pipe's end holds no stderr;
//       after the 401 and again after the kill, the whole run directory, the whole store and the
//       raw bytes of both pipe directions hold no token and (in the pipe) no text of the
//       service's error; a scan that cannot see a part of its tree fails
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_and_a_dead_child_report_closed_reasons_only() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    // The credential passes the account check at the start; then the service revokes it for
    // Messages (a 401 whose body carries an identifying marker).
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let run_dir = run.launched._dir.path().to_path_buf();
    let fixtures = vec![
        run_config(&run.launched).join(TEE_OUT),
        run_config(&run.launched).join(TEE_IN),
    ];
    mock.oauth_revoke_messages();
    run.session().send_turn("t1", "hello").await.unwrap();
    let frames = until(run.session(), |f| {
        matches!(f, BridgeFrame::TurnResult { .. })
    })
    .await;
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
    // The tokens of the profile, and the ones the refresh after the 401 issued (the store holds
    // those now): all of them are looked for, at each stop.
    let tokens_now = || {
        let mut tokens = mock.oauth_issued();
        tokens.extend([profile.access.clone(), profile.refresh.clone()]);
        tokens
    };
    let places = |run: &Watched| Places {
        run_dir: &run_dir,
        store: &profile.dir,
        ipc_out: tee_bytes(&run_root(&run.launched), TEE_OUT),
        ipc_in: run.input_bytes(),
        fixtures: fixtures.clone(),
    };

    // Positive controls: the scan does find a token where one is meant to be (the credential
    // file of the store), the pipe holds the 401's turn result, and the service's error text
    // is found where the CLI itself wrote it: its transcript copy, the one file.
    let tokens = tokens_now();
    assert!(
        tokens.len() >= 4,
        "the refresh issued new tokens: {}",
        tokens.len()
    );
    let after_401 = findings(&places(&run), &tokens, mock::REVOKED_MARKER);
    assert_eq!(after_401.store_hits, [".credentials.json"], "{after_401:?}");
    assert!(contains(&places(&run).ipc_out, "turn_result"));
    assert!(contains(&places(&run).ipc_out, "401"));
    // And the host's side of the pipe was recorded: the turn this test sent is in it.
    assert!(
        contains(&places(&run).ipc_in, "hello") && contains(&places(&run).ipc_in, "input_begin"),
        "the host to bridge bytes hold the turn that was sent"
    );
    let error_text_files = scan_tree(&run_dir, &[mock::REVOKED_MARKER.to_owned()], &fixtures)
        .expect("the run directory is scanned whole");
    assert!(
        error_text_files.hits.len() == 1 && error_text_files.hits[0].ends_with(".jsonl"),
        "the service's error text is in the CLI transcript only: {:?}",
        error_text_files.hits
    );
    // The findings: no token in the run directory or the pipe; the store has it in the
    // credential file only.
    assert!(
        after_401.run_read >= 1 && after_401.ipc_bytes > 0,
        "{after_401:?}"
    );
    assert_eq!(
        (after_401.run_hits.clone(), after_401.ipc_hits),
        (Vec::<String>::new(), 0),
        "after the 401: {after_401:?}"
    );

    let claude = tree::tree(run.session().host_pid().unwrap())
        .into_iter()
        .find(|p| p.comm == "claude")
        .expect("the Claude Code process");
    // The child's own `/work`, `/tmp` and `/home` (tmpfs of its namespace, which the host sees
    // through the process's root while it lives): empty work directory, and no token anywhere.
    // The stand-in bundle's three files are mounted read-only at their own host path, so they
    // appear below `/home` (or `/tmp`) of the child when this test's temporary directory is
    // there (a CI runner's is below `/home/runner`). They are the test's apparatus, named
    // exactly and left out; nothing else is.
    let child_root = PathBuf::from(format!("/proc/{}/root", claude.pid));
    let apparatus: Vec<PathBuf> = ["bundle.json", "entry.mjs", "claude"]
        .iter()
        .map(|name| {
            let path = stub.path().join(name);
            child_root.join(path.strip_prefix("/").expect("an absolute path"))
        })
        .collect();
    let mut inside = Vec::new();
    let mut listing = Vec::new();
    let mut apparatus_seen = 0;
    for dir in ["work", "tmp", "home"] {
        let root = child_root.join(dir);
        let scan = scan_tree(&root, &tokens, &apparatus).unwrap_or_else(|e| panic!("{e}"));
        apparatus_seen += scan.fixtures;
        inside.push((dir, scan.files, scan.symlinks, scan.hits));
        // What a mismatch shows: each entry's path, type and size, never its content.
        for (path, kind) in entries_under(&root) {
            let size = std::fs::symlink_metadata(&path).map_or(0, |m| m.len());
            let kind = if kind.is_dir() {
                "dir"
            } else if kind.is_file() {
                "file"
            } else if kind.is_symlink() {
                "link"
            } else {
                "other"
            };
            listing.push(format!(
                "{} {kind} {size}",
                path.strip_prefix(&root).unwrap_or(&path).display()
            ));
        }
    }
    let below_child_dirs = ["/home/", "/tmp/", "/work/"]
        .iter()
        .any(|dir| stub.path().starts_with(dir));
    assert_eq!(
        apparatus_seen,
        if below_child_dirs { 3 } else { 0 },
        "the stand-in files are where the mount puts them, and nowhere else"
    );
    assert_eq!(
        inside,
        [
            ("work", 0, 0, Vec::<String>::new()),
            ("tmp", 0, 0, Vec::<String>::new()),
            ("home", 0, 0, Vec::<String>::new()),
        ],
        "the child's work, tmp and home directories after the 401; entries below them: {listing:?}"
    );
    let status = std::process::Command::new("kill")
        .args(["-9", &claude.pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let mut fatal = None;
    let end = loop {
        match tokio::time::timeout(WAIT, run.session().next_frame())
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
    let tokens = tokens_now();
    let after_kill = findings(&places(&run), &tokens, mock::REVOKED_MARKER);
    assert!(contains(&places(&run).ipc_out, "cli_exit"));
    assert!(
        contains(&places(&run).ipc_in, "hello") && contains(&places(&run).ipc_in, "input_begin"),
        "the host to bridge bytes still hold the turn that was sent"
    );
    assert!(
        after_kill.run_read >= 1 && after_kill.ipc_bytes > after_401.ipc_bytes,
        "{after_kill:?}"
    );
    assert_eq!(
        (
            after_kill.run_hits.clone(),
            after_kill.store_hits.clone(),
            after_kill.ipc_hits
        ),
        (
            Vec::<String>::new(),
            vec![".credentials.json".to_owned()],
            0
        ),
        "after the kill: {after_kill:?}"
    );
    assert!(
        matches!(&end, BridgeError::Eof { stderr_tail } if stderr_tail.is_empty()),
        "{end}"
    );
    // Every place a failure is shown from: the error's text, the kept stderr, the frames.
    let shown = format!(
        "{end} {end:?} {} {frames:?} {fatal:?}",
        run.session().stderr_tail_text()
    );
    for secret in tokens
        .iter()
        .map(String::as_str)
        .chain([mock::REVOKED_MARKER])
    {
        assert!(!shown.contains(secret), "a diagnostic shows {secret}");
    }
}

// Given: trees with a file nobody can read, a directory nobody can list, a link to a directory
//        outside that holds a secret, a link whose target text is the secret, a dangling link,
//        a FIFO, and a file holding a secret
// When: each is scanned
// Then: an unreadable file or directory is an error (the scan never skips what it could not
//       see); a link is counted and not followed (the outside secret is not found through it,
//       a dangling one is no error); the target text of a link and a file holding a secret are
//       hits; a FIFO is counted and not opened; a fixture is counted and left out
#[test]
fn the_scan_of_a_tree_fails_on_what_it_cannot_see_and_does_not_follow_links() {
    let secret = unique("scan-secret");
    let secrets = vec![secret.clone()];
    let dir = private_dir();
    let outside = private_dir();
    std::fs::write(outside.path().join("hidden.txt"), &secret).unwrap();

    let tree = dir.path().join("tree");
    std::fs::create_dir(&tree).unwrap();
    std::fs::write(tree.join("plain.txt"), "nothing").unwrap();
    std::os::unix::fs::symlink(outside.path(), tree.join("link-to-dir")).unwrap();
    std::os::unix::fs::symlink("/nowhere/at/all", tree.join("dangling")).unwrap();
    let fifo = std::process::Command::new("mkfifo")
        .arg(tree.join("pipe"))
        .status()
        .unwrap();
    assert!(fifo.success());
    std::fs::write(tree.join("fixture.bin"), &secret).unwrap();
    let scan = scan_tree(&tree, &secrets, &[tree.join("fixture.bin")]).unwrap();
    assert_eq!(
        scan,
        Scan {
            files: 1,
            symlinks: 2,
            directories: 0,
            others: 1,
            fixtures: 1,
            hits: vec![]
        },
        "links are not followed, the FIFO is not opened, the fixture is left out"
    );

    std::os::unix::fs::symlink(format!("/x/{secret}"), tree.join("telltale")).unwrap();
    std::fs::write(tree.join("holder.txt"), format!("a {secret} b")).unwrap();
    let scan = scan_tree(&tree, &secrets, &[tree.join("fixture.bin")]).unwrap();
    assert_eq!(scan.hits, ["holder.txt", "telltale"]);

    let closed_file = tree.join("closed.txt");
    std::fs::write(&closed_file, "x").unwrap();
    private(&closed_file, 0o000);
    assert!(
        std::fs::read(&closed_file).is_err(),
        "the test must not run as a user that reads anything"
    );
    let error = scan_tree(&tree, &secrets, &[]).unwrap_err();
    assert!(
        error.starts_with("cannot read ") && error.contains("closed.txt"),
        "{error}"
    );
    private(&closed_file, 0o600);

    let closed_dir = tree.join("closed-dir");
    std::fs::create_dir(&closed_dir).unwrap();
    std::fs::write(closed_dir.join("inner.txt"), &secret).unwrap();
    private(&closed_dir, 0o000);
    let error = scan_tree(&tree, &secrets, &[]).unwrap_err();
    assert!(
        error.starts_with("cannot list ") && error.contains("closed-dir"),
        "{error}"
    );
    private(&closed_dir, 0o700);
    let scan = scan_tree(&tree, &secrets, &[]).unwrap();
    assert!(
        scan.hits.contains(&"closed-dir/inner.txt".to_owned()),
        "{:?}",
        scan.hits
    );
}

// ---- what the store looks like ------------------------------------------------------------
/// The names in a store, sorted.
fn store_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Writes the credential file over: a new inode, as an atomic update does.
fn replace_credentials(dir: &Path) {
    let bytes = std::fs::read(dir.join(".credentials.json")).unwrap();
    let temporary = dir.join(format!(".credentials.json.tmp.{:08x}", rand_u32()));
    std::fs::write(&temporary, bytes).unwrap();
    private(&temporary, 0o600);
    std::fs::rename(&temporary, dir.join(".credentials.json")).unwrap();
}

fn rand_u32() -> u32 {
    u32::from_be_bytes(uuid::Uuid::new_v4().as_bytes()[..4].try_into().unwrap())
}

// ---- stand-in bundles for the diagnostics tests (R3-DIAG) ---------------------------------
//
// The real bundle's Node, loader and read-only closure are reused (as in the bridge suite's
// `old_bridge_bundle`); only the entry point and the "CLI" are small files of a directory of
// their own, so the product's `open`, isolation and protocol are untouched.

/// Where the tee entry keeps the raw bytes of the two pipes (inside the run's own directory,
/// which the host sees as `<run>/config`).
const TEE_OUT: &str = ".pipe-out.bin";
const TEE_IN: &str = ".pipe-in.bin";

const TEE_ENTRY: &str = r#"
import { spawn } from "node:child_process";
import { openSync, writeSync, unlinkSync } from "node:fs";
const out = openSync("/session/config/.pipe-out.bin", "a");
const inn = openSync("/session/config/.pipe-in.bin", "a");
const child = spawn(process.execPath, [REAL_ENTRY], { stdio: ["pipe", "pipe", "inherit"] });
child.stdout.on("data", (chunk) => {
  DROP_AT_READY
  writeSync(out, chunk);
  process.stdout.write(chunk);
});
process.stdin.on("data", (chunk) => { writeSync(inn, chunk); child.stdin.write(chunk); });
process.stdin.on("end", () => child.stdin.end());
child.on("close", (code) => process.exit(code ?? 1));
"#;

/// What the stand-in "CLI" does before it hands over to the real one.
enum Cli<'a> {
    /// Hand over at once.
    PassThrough,
    /// Write this marker to stderr first (the real Claude Code's stderr is what a failure
    /// would carry; the stand-in puts an identifying value there).
    Stderr(&'a str),
}

/// What the stand-in entry point is.
enum Entry<'a> {
    /// The real bridge, with both pipes copied to files of the run's config directory.
    Tee,
    /// The same, and the credential file of the store is removed at the moment the ready frame
    /// passes, before the host has read it.
    TeeThenCredentialGone,
    /// A bridge that writes this marker to its own stderr and closes its stdout shortly
    /// after the write has been delivered.
    NoisyAndGone(&'a str),
}

fn stand_in_bundle(dir: &Path, entry: Entry<'_>, cli: Cli<'_>) -> BridgeBundle {
    use sha2::{Digest, Sha256};
    let real = std::env::var_os("EVORCH_CLAUDE_AGENT_SDK_BUNDLE").expect("the bundle");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(Path::new(&real).join("bundle.json")).unwrap())
            .unwrap();
    let real_entry = manifest["entry"].as_str().unwrap().to_owned();
    let real_cli = manifest["cli"].as_str().unwrap().to_owned();
    let node = manifest["node"].as_str().unwrap().to_owned();

    let entry_source = match entry {
        Entry::Tee => TEE_ENTRY
            .replace("REAL_ENTRY", &json!(real_entry).to_string())
            .replace("DROP_AT_READY", ""),
        Entry::TeeThenCredentialGone => TEE_ENTRY
            .replace("REAL_ENTRY", &json!(real_entry).to_string())
            .replace(
                "DROP_AT_READY",
                "if (chunk.includes('\"type\":\"ready\"')) { try { unlinkSync(\"/session/auth/.credentials.json\"); } catch {} }",
            ),
        Entry::NoisyAndGone(marker) => format!(
            "process.stderr.write({} + \"\\n\", () => setTimeout(() => process.exit(0), 700));\n",
            json!(marker)
        ),
    };
    let entry_path = dir.join("entry.mjs");
    std::fs::write(&entry_path, entry_source).unwrap();

    let noise = match cli {
        Cli::PassThrough => String::new(),
        Cli::Stderr(marker) => format!("process.stderr.write({} + \"\\n\");\n", json!(marker)),
    };
    let wrapper = format!(
        "#!{node}\nconst {{ spawn }} = require(\"node:child_process\");\n\
         require(\"node:fs\").appendFileSync(\"/session/config/.cli-starts\", process.pid + \"\\n\");\n{noise}\
         const child = spawn({}, process.argv.slice(2), {{ stdio: \"inherit\" }});\n\
         child.on(\"exit\", (code, signal) => process.exit(code ?? (signal ? 137 : 1)));\n",
        json!(real_cli)
    );
    let cli_path = dir.join("claude");
    std::fs::write(&cli_path, wrapper).unwrap();
    std::fs::set_permissions(&cli_path, std::fs::Permissions::from_mode(0o755)).unwrap();

    manifest["entry"] = json!(entry_path);
    manifest["cli"] = json!(cli_path);
    manifest["cli_sha256"] = json!(
        Sha256::digest(std::fs::read(&cli_path).unwrap())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    );
    let ro = manifest["ro_paths"].as_array_mut().unwrap();
    ro.push(json!(dir));
    if let Some(real_dir) = Path::new(&real_entry).parent().and_then(Path::parent) {
        ro.push(json!(real_dir));
    }
    std::fs::write(dir.join("bundle.json"), manifest.to_string()).unwrap();
    BridgeBundle::open(dir).expect("the stand-in bundle")
}

/// The process IDs (in the sandbox's namespace) of the Claude Code launches this run's stand-in
/// recorded, one per start, in the config directory `config`.
fn cli_starts(config: &Path) -> Vec<String> {
    std::fs::read_to_string(config.join(".cli-starts"))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// A `bwrap` that swaps the credential store for `decoy` at the moment the launch asks the
/// sandbox to mount it (an argument that names `/session/auth`), and otherwise is the real one.
/// Whatever was checked before is then not what is mounted.
fn swapping_bwrap(dir: &Path, store: &Path, decoy: &Path) -> PathBuf {
    let on_path = |name: &str| {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    };
    let real = on_path("bwrap").unwrap_or_else(|| {
        PathBuf::from("/nix/store/lqndphylsxqwbwm804n473pb4sqb98sh-bubblewrap-0.11.2/bin/bwrap")
    });
    // The launcher starts bwrap with an empty environment: every program is named in full.
    let mv = on_path("mv").expect("mv");
    let script = dir.join("bwrap");
    let text = format!(
        "#!/bin/sh\nfor argument in \"$@\"; do\n  if [ \"$argument\" = /session/auth ]; then\n    {mv} \"{store}\" \"{store}.moved\" && {mv} \"{decoy}\" \"{store}\"\n  fi\ndone\nexec \"{real}\" \"$@\"\n",
        mv = mv.display(),
        store = store.display(),
        decoy = decoy.display(),
        real = real.display(),
    );
    std::fs::write(&script, text).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

/// A marker of the kind a failing child could print: made now, so no source file holds it.
fn marker(kind: &str) -> String {
    unique(&format!("marker-{kind}"))
}

fn kill_claude(session: &BridgeSession) {
    let mut killed = 0;
    for process in tree::tree(session.host_pid().expect("host pid")) {
        if process.comm == "claude" {
            let status = std::process::Command::new("kill")
                .args(["-9", &process.pid.to_string()])
                .status()
                .unwrap();
            assert!(status.success());
            killed += 1;
        }
    }
    assert!(killed >= 1, "no Claude Code process was found to end");
}

/// The raw bytes of one pipe direction as the tee entry kept them. A file that is missing or
/// cannot be read is a failure of the test, never an empty record.
fn tee_bytes(run: &Path, name: &str) -> Vec<u8> {
    let path = run.join("config").join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("the tee file {name} is not readable: {e}"))
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
}

enum Shape {
    Offline,
    Live,
}

/// Starts a session of `shape` over `bundle`; the profile and mock are the live ones.
async fn start_shape(
    shape: &Shape,
    bundle: BridgeBundle,
    mock: &Mock,
    profile: &Profile,
    run: &Path,
) -> (Result<BridgeSession, BridgeError>, SpawnLedger) {
    let ca = run.join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let upstream = LoopbackUpstream::new(mock.addr, ca).unwrap();
    let ledger = SpawnLedger::new();
    let config = match shape {
        Shape::Offline => BridgeConfig::offline(
            bundle,
            run.to_path_buf(),
            "claude-sonnet-4-6".to_owned(),
            "Offline test.".to_owned(),
            catalog(),
            ledger.clone(),
            upstream,
        ),
        Shape::Live => BridgeConfig::live(
            bundle,
            run.to_path_buf(),
            "claude-sonnet-4-6".to_owned(),
            "Offline test.".to_owned(),
            catalog(),
            ledger.clone(),
            LiveProfile::new(profile.dir.clone(), profile.account()).redirected_to(upstream),
        ),
    };
    (BridgeSession::start(config).await, ledger)
}

// Given: a stand-in "CLI" that writes an identifying value to its real stderr and a real
//        Claude Code behind it, run offline (the positive control) and live
// When: the Claude Code process is ended after ready and the host reads what arrives
// Then: offline, the value is in the fatal frame's detail and in the raw bytes of the pipe;
//       live, the fatal frame is the closed `cli_exit` with its fixed message and no detail,
//       the value is nowhere in the raw bytes, the error text, the kept stderr or the frames
#[tokio::test(flavor = "multi_thread")]
async fn a_cli_stderr_reaches_the_pipe_offline_and_never_live() {
    for shape in [Shape::Offline, Shape::Live] {
        let live = matches!(shape, Shape::Live);
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        profile.serve(&mock);
        let stub = private_dir();
        let value = marker("cli-stderr");
        let bundle = stand_in_bundle(stub.path(), Entry::Tee, Cli::Stderr(&value));
        let run = private_dir();
        let (session, _ledger) = start_shape(&shape, bundle, &mock, &profile, run.path()).await;
        let mut session = session.unwrap_or_else(|e| panic!("live={live}: {e}"));
        kill_claude(&session);
        let mut frames = Vec::new();
        let end = loop {
            match tokio::time::timeout(WAIT, session.next_frame())
                .await
                .expect("the end of the child was not reported")
            {
                Ok(frame) => frames.push(frame),
                Err(error) => break error,
            }
        };
        let fatal = frames.iter().find_map(|f| match f {
            BridgeFrame::Fatal {
                code,
                message,
                detail,
            } => Some((code.clone(), message.clone(), detail.clone())),
            _ => None,
        });
        let (code, message, detail) =
            fatal.unwrap_or_else(|| panic!("live={live}: no fatal frame in {frames:?}"));
        assert_eq!(
            code, "cli_exit",
            "live={live}: the SDK ended for another reason first"
        );
        let wire = tee_bytes(run.path(), TEE_OUT);
        assert!(!wire.is_empty(), "the pipe was observed");
        let shown = format!("{frames:?} {end} {end:?} {}", session.stderr_tail_text());
        if live {
            assert_eq!(message, "Claude Code exited");
            assert_eq!(detail, None);
            assert!(
                !contains(&wire, &value),
                "the value is in the raw bytes of the pipe"
            );
            assert!(!shown.contains(&value), "the value is shown: {shown}");
        } else {
            assert!(
                contains(&wire, &value),
                "the positive control: the raw bytes of an offline pipe carry the stderr"
            );
            assert!(format!("{detail:?}").contains(&value));
        }
    }
}

// Given: a bridge stand-in that writes an identifying value to its own stderr and closes
// When: it is launched offline (the positive control) and live
// Then: offline, the end of the pipe carries the value in `Eof.stderr_tail`; live, the tail is
//       empty and the value is in neither the error's text nor its debug form
#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_stderr_reaches_the_end_of_the_pipe_offline_and_never_live() {
    for shape in [Shape::Offline, Shape::Live] {
        let live = matches!(shape, Shape::Live);
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        profile.serve(&mock);
        let stub = private_dir();
        let value = marker("bridge-stderr");
        let bundle = stand_in_bundle(stub.path(), Entry::NoisyAndGone(&value), Cli::PassThrough);
        let run = private_dir();
        let (session, ledger) = start_shape(&shape, bundle, &mock, &profile, run.path()).await;
        let error = session
            .err()
            .unwrap_or_else(|| panic!("live={live}: the stand-in must not start"));
        let BridgeError::Eof { stderr_tail } = &error else {
            panic!("live={live}: expected the end of the pipe, got {error}");
        };
        if live {
            assert_eq!(stderr_tail, "");
            assert!(!format!("{error} {error:?}").contains(&value));
        } else {
            assert!(
                stderr_tail.contains(&value),
                "the positive control: {stderr_tail:?}"
            );
        }
        assert_eq!(ledger.child_stats().unconfirmed, 0);
    }
}

// ---- R3: the store that was checked is the store that is mounted (D) ----------------------

/// A second private directory with a usable credential of the same profile, to put in the
/// store's place.
fn decoy_store(root: &Path, profile: &Profile) -> PathBuf {
    let decoy = root.join("decoy");
    std::fs::create_dir_all(&decoy).unwrap();
    private(&decoy, 0o700);
    let file = decoy.join(".credentials.json");
    std::fs::copy(profile.dir.join(".credentials.json"), &file).unwrap();
    private(&file, 0o600);
    decoy
}

// Given: a store that is swapped for another directory at the moment the launch asks the
//        sandbox to mount it (after the store was opened and judged)
// When: the live launch starts
// Then: it is the typed \`StoreChanged\` refusal, Claude Code was never started (its stand-in
//       recorded no start), the service saw no HTTP request at all, and nothing of the launch
//       is left
#[tokio::test(flavor = "multi_thread")]
async fn a_store_swapped_before_the_mount_never_starts_claude_code() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let decoy = decoy_store(root.path(), &profile);
    let stub = private_dir();
    let bwrap = swapping_bwrap(stub.path(), &profile.dir, &decoy);
    let bundle = stand_in_bundle(stub.path(), Entry::Tee, Cli::PassThrough);
    let launched = Spec::new(&mock, &profile, profile.account())
        .bundle(bundle)
        .bwrap(bwrap)
        .launch()
        .await;
    assert_eq!(refusal_of(&launched), AuthRefusal::StoreChanged);
    assert!(
        root.path().join("profile.moved").is_dir(),
        "the swap happened: the original store was moved away"
    );
    assert_eq!(cli_starts(&run_config(&launched)), Vec::<String>::new());
    assert_eq!(mock.seen_requests(), Vec::<(String, String)>::new());
    assert_eq!(mock.requests().len(), 0);
    assert_eq!(mock.profile_bearers().len(), 0);
    let stats = launched.ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true)
    );
}

// Given: a profile directory that is the run's own directory, or holds it
// When: the live launch starts
// Then: it is the typed overlap refusal before anything is spawned
#[tokio::test(flavor = "multi_thread")]
async fn a_store_that_overlaps_the_run_is_refused_before_anything_starts() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    for label in ["holds the run", "is the run's config"] {
        let dir = private_dir();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, &mock.ca_pem).unwrap();
        let session = dir.path().join("session");
        let config_dir = session.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        private(&session, 0o700);
        private(&config_dir, 0o700);
        let store = if label == "holds the run" {
            session.clone()
        } else {
            config_dir.clone()
        };
        let ledger = SpawnLedger::new();
        let live = LiveProfile::new(store, profile.account())
            .redirected_to(LoopbackUpstream::new(mock.addr, ca).unwrap());
        let config = BridgeConfig::live(
            bundle(),
            session,
            "claude-sonnet-4-6".to_owned(),
            "Offline test.".to_owned(),
            catalog(),
            ledger.clone(),
            live,
        );
        let refused = BridgeSession::start(config).await.err().expect("refused");
        assert!(
            matches!(
                refused,
                BridgeError::Auth(AuthRefusal::Profile(ProfileProblem::OverlapsRun))
            ),
            "{label}: {refused}"
        );
        assert_eq!(ledger.child_stats().registered, 0, "{label}");
    }
}

// ---- R3: the refresh lock and its remains (L) ----------------------------------------------

// Given: an expired profile, a first session whose refresh request was received by the service
//        and is held (the CLI holds its lock and its owner file now), and a second session
// When: the second session starts while the first one holds the lock
// Then: the second session's check of the store passes (its launch goes on to spawn the sandbox)
//       although the lock and its owner file are there; after the refresh is let through both
//       sessions infer, one grant was made, no old refresh token was posted, and a third later
//       session infers with the latest token
#[tokio::test(flavor = "multi_thread")]
async fn a_second_session_passes_the_check_while_the_first_holds_the_refresh_lock() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    profile.serve(&mock);
    mock.oauth_hold_refresh();
    let first = launch(&mock, &profile, profile.account());
    tokio::pin!(first);
    tokio::select! {
        () = mock.wait_refresh_received(1) => {}
        _ = &mut first => panic!("the first launch ended while its refresh was held"),
    }
    let held = store_names(&profile.dir);
    assert!(held.contains(&".oauth_refresh.lock".to_owned()), "{held:?}");
    assert!(
        held.contains(&".oauth_refresh.lock.owner".to_owned()),
        "{held:?}"
    );

    let second_ledger = SpawnLedger::new();
    let second = Spec::new(&mock, &profile, profile.account())
        .ledger(&second_ledger)
        .launch();
    tokio::pin!(second);
    let passed = async {
        while second_ledger.child_stats().registered == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::select! {
        () = passed => {}
        refused = &mut second => panic!(
            "the second session was stopped while the lock was held: {:?}",
            refused.session.as_ref().err().map(ToString::to_string)
        ),
    }
    mock.oauth_release_refresh();
    let (mut first, mut second) = tokio::join!(first, second);
    let a = run_turn(session_of(&mut first), "ta", "hello a").await;
    let b = run_turn(session_of(&mut second), "tb", "hello b").await;
    assert!(reply_of(&a).starts_with("Mock reply"), "{a:#?}");
    assert!(reply_of(&b).starts_with("Mock reply"), "{b:#?}");
    let oauth = mock.oauth_stats();
    assert_eq!(oauth.grants, 1);
    assert_eq!(
        (oauth.refused_refresh_tokens, oauth.unauthorized_messages),
        (0, 0)
    );
    let mut third = launch(&mock, &profile, profile.account()).await;
    let c = run_turn(session_of(&mut third), "tc", "hello c").await;
    assert!(reply_of(&c).starts_with("Mock reply"), "{c:#?}");
    assert_eq!(mock.requests().len(), 3);
}

/// The processes of \`root\`'s sandbox that are Claude Code (or its stand-in), found through the
/// bridge launcher whose command line names the run's own directory.
fn claude_pids_of_run(root: &Path) -> Vec<u32> {
    let mut found = Vec::new();
    let needle = root.to_string_lossy().into_owned();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if String::from_utf8_lossy(&cmdline).contains(&needle) {
            found.extend(
                tree::tree(pid)
                    .into_iter()
                    .filter(|process| process.comm == "claude")
                    .map(|process| process.pid),
            );
        }
    }
    found
}

// Given: a first session killed while it holds the refresh lock (the lock directory and its
//        owner file stay behind, as a dead holder leaves them), the lock made old, and a profile
//        of another account next to it
// When: a second session starts from the same profile
// Then: the leftovers are neither refused nor removed by the host: they are still there when the
//       second launch has gone on to spawn its sandbox; the CLI deals with the stale lock itself
//       and the second session infers; the other profile is untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_lock_left_by_a_dead_holder_is_neither_refused_nor_removed_by_the_host() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    profile.serve(&mock);
    let other_root = private_dir();
    let other = Profile::create(other_root.path(), "max", false);
    let other_before = std::fs::read(other.dir.join(".credentials.json")).unwrap();

    mock.oauth_hold_refresh();
    let first_dir = private_dir();
    let first_root = first_dir.path().to_path_buf();
    let first = Spec::new(&mock, &profile, profile.account())
        .in_dir(first_dir)
        .launch();
    tokio::pin!(first);
    tokio::select! {
        () = mock.wait_refresh_received(1) => {}
        _ = &mut first => panic!("the first launch ended while its refresh was held"),
    }
    let victims = claude_pids_of_run(&first_root);
    assert!(
        !victims.is_empty(),
        "no Claude Code process of the first run was found"
    );
    for pid in victims {
        assert!(
            std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
    let ended = first.await;
    assert!(ended.session.is_err(), "the first launch is over");
    // The service answers the dead holder's request with a refusal (nobody reads it), and
    // is willing again afterwards: the second session's own refresh must not be a victim of it.
    mock.oauth_refuse_all();
    mock.oauth_release_refresh();
    while mock.oauth_stats().refused_refresh_tokens == 0 {
        tokio::task::yield_now().await;
    }
    mock.oauth_accept();
    let remains = store_names(&profile.dir);
    assert!(
        remains.contains(&".oauth_refresh.lock".to_owned()),
        "{remains:?}"
    );
    assert!(
        remains.contains(&".oauth_refresh.lock.owner".to_owned()),
        "{remains:?}"
    );
    // The lock is past its stale limit, as it would be a minute later.
    let old = std::time::SystemTime::now() - Duration::from_secs(300);
    std::fs::File::open(profile.dir.join(".oauth_refresh.lock"))
        .unwrap()
        .set_modified(old)
        .unwrap();

    let ledger = SpawnLedger::new();
    let second = Spec::new(&mock, &profile, profile.account())
        .ledger(&ledger)
        .launch();
    tokio::pin!(second);
    let spawned = async {
        while ledger.child_stats().registered == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        () = spawned => {}
        refused = &mut second => panic!(
            "the leftovers were refused: {:?}",
            refused.session.as_ref().err().map(ToString::to_string)
        ),
    }
    let after_check = store_names(&profile.dir);
    assert!(
        after_check.contains(&".oauth_refresh.lock".to_owned())
            && after_check.contains(&".oauth_refresh.lock.owner".to_owned()),
        "the host removed what a dead holder left: {after_check:?}"
    );
    let mut second = second.await;
    let frames = run_turn(session_of(&mut second), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(
        std::fs::read(other.dir.join(".credentials.json")).unwrap(),
        other_before,
        "the other profile was not touched"
    );
}

// ---- R3: what was shown is the credential that is used (G) --------------------------------

/// A live session over the stand-in bundle, with the raw bytes of its pipes kept: the run's
/// directory and the start counter come with it.
struct Watched {
    launched: Launch,
}

async fn watched(mock: &Mock, profile: &Profile, stub: &Path) -> Watched {
    let bundle = stand_in_bundle(stub, Entry::Tee, Cli::PassThrough);
    Watched {
        launched: Spec::new(mock, profile, profile.account())
            .bundle(bundle)
            .launch()
            .await,
    }
}

impl Watched {
    fn session(&mut self) -> &mut BridgeSession {
        session_of(&mut self.launched)
    }

    fn input_bytes(&self) -> Vec<u8> {
        tee_bytes(&run_root(&self.launched), TEE_IN)
    }
}

fn assert_refused(result: &Result<(), BridgeError>, which: AuthRefusal, what: &str) {
    assert!(
        matches!(result, Err(BridgeError::Auth(refusal)) if *refusal == which),
        "{what}: {result:?}"
    );
}

// Given: a live session that is ready, and the credential file then replaced by another
//        account's credential that the service would accept
// When: the first input is handed to the session, and then another one
// Then: both are the typed generation refusal; the pipe received no input frame at all; the
//       service saw no Messages request; the session's tree is gone
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_that_changes_after_ready_stops_the_first_input_and_each_later_one() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    assert!(
        !run.input_bytes().is_empty(),
        "the start frame went through the tee"
    );

    // Account B holds the credential now, and the service knows B's tokens.
    let b = Profile {
        account_uuid: unique("account-b"),
        access: unique("synthetic-access-b"),
        refresh: unique("synthetic-refresh-b"),
        ..profile.clone()
    };
    b.serve(&mock);
    after_the_clock_moved(&profile.dir);
    b.write_credentials("max", false);
    private(&profile.dir.join(".credentials.json"), 0o600);

    let before = run.input_bytes();
    let first = run.session().send_turn("t1", "hello").await;
    assert_refused(
        &first,
        AuthRefusal::CredentialGenerationChanged,
        "first input",
    );
    let second = run.session().send_turn("t2", "hello again").await;
    assert_refused(
        &second,
        AuthRefusal::CredentialGenerationChanged,
        "later input",
    );
    assert_eq!(
        run.input_bytes(),
        before,
        "not one byte of an input frame was written"
    );
    assert!(!contains(&run.input_bytes(), "input_begin"));
    assert_eq!(mock.requests().len(), 0);
    let stats = run.launched.ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true)
    );
}

// Given: a live session that has completed a turn, and then the credential file changing
// When: the next turn is handed to it
// Then: it is refused, the number of Messages requests stays what it was, and the pipe got
//       nothing for it
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_that_changes_between_turns_stops_the_next_turn() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let frames = run_turn(run.session(), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    assert_eq!(mock.requests().len(), 1);
    let before = run.input_bytes();
    replace_credentials(&profile.dir);
    let refused = run.session().send_turn("t2", "again").await;
    assert_refused(
        &refused,
        AuthRefusal::CredentialGenerationChanged,
        "second turn",
    );
    assert_eq!(run.input_bytes(), before);
    assert_eq!(mock.requests().len(), 1);
}

// Given: live sessions, and one change at a time to the store after the first turn
// When: the next turn is handed over
// Then: a new inode (an atomic replacement), the same inode rewritten with another size, and the
//       same inode rewritten with the same bytes later each stop the turn (and nothing is sent);
//       the lock directory and its owner file appearing do not, and the turn goes through
#[tokio::test(flavor = "multi_thread")]
async fn only_a_change_of_the_credential_file_is_a_new_generation() {
    for change in ["replace", "grow", "same bytes", "lock appears"] {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        profile.serve(&mock);
        let mut launched = launch(&mock, &profile, profile.account()).await;
        run_turn(session_of(&mut launched), "t1", "hello").await;
        after_the_clock_moved(&profile.dir);
        let file = profile.dir.join(".credentials.json");
        match change {
            "replace" => replace_credentials(&profile.dir),
            "grow" => {
                let mut credentials = profile.credentials();
                credentials["claudeAiOauth"]["rateLimitTier"] = json!("default_claude_max_20x");
                std::fs::write(&file, credentials.to_string()).unwrap();
            }
            "same bytes" => {
                use std::io::Write;
                let bytes = std::fs::read(&file).unwrap();
                let mut open = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
                open.write_all(&bytes).unwrap();
            }
            _ => {
                let lock = profile.dir.join(".oauth_refresh.lock");
                std::fs::create_dir(&lock).unwrap();
                std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o755)).unwrap();
                let owner = profile.dir.join(".oauth_refresh.lock.owner");
                std::fs::write(&owner, "owner").unwrap();
                std::fs::set_permissions(&owner, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        let result = session_of(&mut launched).send_turn("t2", "again").await;
        if change == "lock appears" {
            assert!(result.is_ok(), "{change}: {result:?}");
            until(session_of(&mut launched), |f| {
                matches!(f, BridgeFrame::TurnResult { .. })
            })
            .await;
            assert_eq!(mock.requests().len(), 2, "{change}");
        } else {
            assert_refused(&result, AuthRefusal::CredentialGenerationChanged, change);
            assert_eq!(mock.requests().len(), 1, "{change}");
        }
    }
}

// Given: a started session whose stored credential file is replaced while a refresh is going on
//        (an expired profile), with the stand-in that counts the starts of Claude Code
// When: the launch is made once for a profile that is fresh, once for one that needs a refresh,
//       and once for one whose file is replaced all the time
// Then: the fresh profile starts Claude Code once; the refreshing one starts it twice (the first
//       attempt is gone before the second one is made, and the new proof is the new
//       credential's) and no Messages request was made before the ready of the second; the one
//       that changes for ever stops after the second attempt with the typed refusal
#[tokio::test(flavor = "multi_thread")]
async fn a_start_is_repeated_once_when_the_credential_changed_under_it() {
    // Unchanged: one start.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let run = watched(&mock, &profile, stub.path()).await;
    assert_eq!(cli_starts(&run_config(&run.launched)).len(), 1);

    // A refresh during the start: two starts, the second with the rotated credential.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    assert_eq!(cli_starts(&run_config(&run.launched)).len(), 2);
    assert_eq!(
        mock.requests().len(),
        0,
        "nothing was sent before the second ready"
    );
    assert_eq!(mock.oauth_stats().grants, 1);
    let lookups = mock.profile_bearers();
    assert!(
        lookups.last() == Some(&Some(mock.oauth_stats().access)),
        "the proof that counts was asked for with the rotated credential: {lookups:?}"
    );
    let frames = run_turn(run.session(), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    let stats = run.launched.ledger.child_stats();
    assert_eq!(stats.unconfirmed, 0);
    assert_eq!(
        stats.registered - stats.reaped,
        1,
        "only the second attempt is alive"
    );

    // A file that is replaced all the time: the second attempt is the last.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let changer = {
        let (dir, stop) = (profile.dir.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                replace_credentials(&dir);
                std::thread::yield_now();
            }
        })
    };
    let bundle = stand_in_bundle(stub.path(), Entry::Tee, Cli::PassThrough);
    let run = Spec::new(&mock, &profile, profile.account())
        .bundle(bundle)
        .launch()
        .await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    changer.join().unwrap();
    assert_eq!(refusal_of(&run), AuthRefusal::CredentialGenerationChanged);
    assert_eq!(
        cli_starts(&run_config(&run)).len(),
        2,
        "never a third start"
    );
    assert_eq!(mock.requests().len(), 0);
    let stats = run.ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true)
    );
}

// Given: a start whose credential file disappears while the ready frame is on its way to the host
//        (a credential that cannot be judged, not a changed one), and a live session whose file
//        becomes a link, or readable by others, after its ready
// When: the start finishes, and the next input is handed over
// Then: the start is the typed "unverifiable" refusal with nothing sent and the tree gone; the
//       input is the same refusal, nothing written to the pipe, nothing sent to the service
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_that_cannot_be_judged_stops_the_start_and_each_input() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let bundle = stand_in_bundle(stub.path(), Entry::TeeThenCredentialGone, Cli::PassThrough);
    let run = Spec::new(&mock, &profile, profile.account())
        .bundle(bundle)
        .launch()
        .await;
    assert_eq!(
        refusal_of(&run),
        AuthRefusal::CredentialGenerationUnverifiable
    );
    assert_eq!(mock.requests().len(), 0);
    let stats = run.ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true)
    );

    for damage in ["a link", "readable by others"] {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        profile.serve(&mock);
        let stub = private_dir();
        let mut run = watched(&mock, &profile, stub.path()).await;
        let file = profile.dir.join(".credentials.json");
        match damage {
            "a link" => {
                let elsewhere = profile.dir.parent().unwrap().join("elsewhere");
                std::fs::rename(&file, &elsewhere).unwrap();
                std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
            }
            _ => private(&file, 0o644),
        }
        let before = run.input_bytes();
        let refused = run.session().send_turn("t1", "hello").await;
        assert_refused(
            &refused,
            AuthRefusal::CredentialGenerationUnverifiable,
            damage,
        );
        assert_eq!(run.input_bytes(), before, "{damage}");
        assert_eq!(mock.requests().len(), 0, "{damage}");
    }
}

const CALL: &str = r#"[call-tool:read_file:{"path":"a.txt"}]"#;

/// Starts a turn that ends in a tool call and returns the call's ID.
async fn tool_call_waiting(run: &mut Watched) -> String {
    run.session().send_turn("t1", CALL).await.unwrap();
    let frames = until(run.session(), |f| matches!(f, BridgeFrame::ToolCall { .. })).await;
    match frames.last() {
        Some(BridgeFrame::ToolCall { call_id, .. }) => call_id.clone(),
        other => panic!("no tool call: {other:?}"),
    }
}

// Given: a live session that waits for the host's answer to a tool call, and then a change of the
//        credential file
// When: a queued user input is handed over (one test), or the tool result (the other)
// Then: it is refused; not a byte of that stream reached the pipe; the number of Messages
//       requests is the one of the tool call; the call is still pending (it was not answered
//       and not turned into an error result); and the session writes nothing more
#[tokio::test(flavor = "multi_thread")]
async fn a_queued_input_is_checked_against_the_credential_too() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let call = tool_call_waiting(&mut run).await;
    assert_eq!(mock.requests().len(), 1);
    let before = run.input_bytes();
    replace_credentials(&profile.dir);
    let refused = run.session().queue_input("q1", "one more thing").await;
    assert_refused(
        &refused,
        AuthRefusal::CredentialGenerationChanged,
        "queued input",
    );
    assert_eq!(run.input_bytes(), before);
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(
        run.session().pending_calls().collect::<Vec<_>>(),
        vec![call.as_str()]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_result_is_checked_against_the_credential_too() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let call = tool_call_waiting(&mut run).await;
    let before = run.input_bytes();
    replace_credentials(&profile.dir);
    let answer = vec![ToolContent::Text {
        text: "contents".to_owned(),
    }];
    let refused = run.session().reply_tool(&call, answer.clone(), false).await;
    assert!(
        matches!(
            &refused,
            Err(BridgeError::Auth(AuthRefusal::CredentialGenerationChanged))
        ),
        "{refused:?}"
    );
    assert_eq!(run.input_bytes(), before);
    assert!(!contains(&run.input_bytes(), "tool_result_begin"));
    assert_eq!(mock.requests().len(), 1);
    assert_eq!(
        run.session().pending_calls().collect::<Vec<_>>(),
        vec![call.as_str()]
    );
    let again = run.session().reply_tool(&call, answer, false).await;
    assert!(
        matches!(
            &again,
            Err(BridgeError::Auth(AuthRefusal::CredentialGenerationChanged))
        ),
        "the session writes nothing more: {again:?}"
    );
    assert_eq!(run.input_bytes(), before);
}

// Given: an offline session that waits for the host's answer to a tool call, whose bridge was
//        stopped and reaped while the host still holds its input pipe
// When: the host answers the call with the right ID and content, twice
// Then: the first answer fails on the write; the second is refused as an unknown call: a call
//       that went to the write is never answered a second time
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_call_stays_answered_when_the_write_fails() {
    let mock = Mock::start().await;
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &mock.ca_pem).unwrap();
    let config = BridgeConfig::offline(
        bundle(),
        dir.path().join("session"),
        "claude-sonnet-4-6".to_owned(),
        "Offline test.".to_owned(),
        catalog(),
        SpawnLedger::new(),
        LoopbackUpstream::new(mock.addr, ca).unwrap(),
    );
    let mut session = BridgeSession::start(config)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    session.send_turn("t1", CALL).await.unwrap();
    let frames = until(&mut session, |f| matches!(f, BridgeFrame::ToolCall { .. })).await;
    let Some(BridgeFrame::ToolCall { call_id, .. }) = frames.last() else {
        panic!()
    };
    session.kill().await.unwrap();
    let answer = vec![ToolContent::Text {
        text: "contents".to_owned(),
    }];
    // The pipe breaks a moment after the group was killed: wait until a write fails, so that
    // the write of the answer below is one that cannot succeed.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while session.send_turn("probe", "x").await.is_ok() {
        assert!(std::time::Instant::now() < deadline, "the pipe never broke");
        tokio::task::yield_now().await;
    }
    let first = session.reply_tool(call_id, answer.clone(), false).await;
    assert!(matches!(&first, Err(BridgeError::Protocol(_))), "{first:?}");
    let second = session.reply_tool(call_id, answer, false).await;
    assert!(
        matches!(&second, Err(BridgeError::UnknownCall(id)) if id == call_id),
        "{second:?}"
    );
    assert_eq!(session.pending_calls().count(), 0);
}
