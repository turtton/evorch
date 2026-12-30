//! Stage 1C: the live launch of the resident SDK bridge, run for real (product bwrap
//! boundary, pinned bundle, restricted relay) against a synthetic dedicated profile and a
//! loopback TLS stand-in for the official hosts. No real account, no real service: every
//! credential below is made when the test runs.
//!
//! These tests are part of the cache gate (non-ignored); like the SDK E2E they need the pinned
//! bundle (`EVORCH_CLAUDE_AGENT_SDK_BUNDLE`) and fail, never skip, without it.

#![cfg(any(target_os = "linux", target_os = "macos"))]

#[path = "claude_agent_sdk_bridge/diag.rs"]
mod diag;
#[path = "claude_agent_sdk_bridge/live_rig.rs"]
mod live_rig;
#[path = "claude_agent_sdk_bridge/mock.rs"]
mod mock;
#[path = "claude_agent_sdk_bridge/profile.rs"]
mod profile;
#[path = "claude_agent_sdk_bridge/tree.rs"]
#[allow(dead_code)]
mod tree;

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

use diag::{
    Cli, Entry, Scan, TEE_IN, TEE_OUT, contains, marker, scan_tree, stand_in_bundle, tee_bytes,
};
#[cfg(target_os = "linux")]
use diag::{Lingering, cli_starts, kill_claude, swapping_bwrap};
use mock::{Arrival, BYTES_PER_TOKEN, Mock, Recorded};
use profile::{Profile, private, private_dir, unique};
use providers::provider::claude_agent_sdk::{
    AccountId, AuthKind, AuthLaunch, AuthRefusal, BridgeBundle, BridgeConfig, BridgeError,
    BridgeFrame, BridgeSession, CatalogTool, LiveProfile, LoopbackUpstream, ProfileProblem,
    ResidentFull, ResidentPermit, ToolContent, credential_check_peak, resident_trees,
    set_max_resident_sessions,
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
    stopping_on_refresh: bool,
    catalog: Option<Vec<CatalogTool>>,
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
            stopping_on_refresh: false,
            catalog: None,
        }
    }

    /// The tools the host declares, in this order (the default is one tool).
    fn catalog(mut self, tools: Vec<CatalogTool>) -> Self {
        self.catalog = Some(tools);
        self
    }

    /// The launch of the measurement: a credential that changes ends it, nothing is checked again.
    fn stopping_on_refresh(mut self) -> Self {
        self.stopping_on_refresh = true;
        self
    }

    /// The SDK session the run owns, under an ID the test knows.
    fn session_id(mut self, id: &str) -> Self {
        self.session_id = Some(id.to_owned());
        self
    }

    fn ledger(mut self, ledger: &SpawnLedger) -> Self {
        self.ledger = ledger.clone();
        self
    }

    fn bundle(mut self, bundle: BridgeBundle) -> Self {
        self.bundle = Some(bundle);
        self
    }

    #[cfg(target_os = "linux")]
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
        let mut live = LiveProfile::new(self.profile.dir.clone(), self.expected)
            .redirected_to(LoopbackUpstream::new(self.mock.addr, ca).unwrap());
        if self.stopping_on_refresh {
            live = live.stopping_on_refresh();
        }
        let mut config = BridgeConfig::live(
            self.bundle.unwrap_or_else(bundle),
            dir.path().join("session"),
            "claude-sonnet-5-5".to_owned(),
            "Offline test.".to_owned(),
            self.catalog.unwrap_or_else(catalog),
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

/// Holds everything `session` launched still. The session is borrowed for as long: whatever
/// reaps the launch takes it mutably.
fn hold(session: &BridgeSession) -> tree::Held<'_> {
    tree::Held::new(session.host_pid().expect("host pid"))
}

fn run_config(launched: &Launch) -> PathBuf {
    launched._dir.path().join("session").join("config")
}

/// The directory of the run (what the tee entry's files are relative to is its `config`).
fn run_root(launched: &Launch) -> PathBuf {
    launched._dir.path().join("session")
}

/// A process's arguments and environment: two files of `/proc` on Linux; on macOS one `ps`
/// line that shows both, which only a process of this user that is not a platform binary gives.
fn argv_and_environ(pid: u32) -> Vec<(&'static str, std::io::Result<Vec<u8>>)> {
    if cfg!(target_os = "macos") {
        let shown = std::process::Command::new("ps")
            .args(["eww", "-o", "command=", "-p", &pid.to_string()])
            .output()
            .map(|out| out.stdout);
        return vec![("argv and environ", shown)];
    }
    vec![
        ("argv", std::fs::read(format!("/proc/{pid}/cmdline"))),
        ("environ", std::fs::read(format!("/proc/{pid}/environ"))),
    ]
}

fn count_in_tree(session: &BridgeSession, needles: &[String]) -> Vec<String> {
    let mut hits = Vec::new();
    let tree = tree::tree(session.host_pid().expect("host pid"));
    let mut readable_environ = 0;
    for process in &tree {
        for (what, bytes) in argv_and_environ(process.pid) {
            let Ok(bytes) = bytes else { continue };
            let names_environ = match what {
                "environ" => !bytes.is_empty(),
                _ => contains(&bytes, "HOME="),
            };
            if what != "argv" && names_environ {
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
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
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

    // The CLI rewrites its config after it has answered (a lock directory and a temporary file
    // come and go), so the run's area is looked at once its tree is confirmed gone.
    session.retire().await.expect("retired");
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
    let isolation = &session.identity().isolation;
    if cfg!(target_os = "macos") {
        // Seatbelt (ADR 0053 D3): no interface list; every direct way out is refused and only
        // the relay port and the stand-in are reached.
        let outcome = |name: &str| isolation.direct.get(name).map(String::as_str);
        assert!(isolation.interfaces.is_empty(), "{isolation:?}");
        for name in ["ipv4", "ipv6", "canary", "unix"] {
            assert_eq!(outcome(name), Some("EPERM"), "{name}: {isolation:?}");
        }
        assert_eq!(outcome("proxy"), Some("CONNECTED"), "{isolation:?}");
        assert_eq!(outcome("security"), Some("standin"), "{isolation:?}");
    } else {
        assert_eq!(isolation.interfaces, vec!["lo".to_owned()]);
        assert!(
            isolation
                .direct
                .values()
                .all(|outcome| outcome == "ENETUNREACH")
        );
    }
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

// The CLI takes its initialization account snapshot independently of clearing the rejected
// token. Until the store is known to be cleared, a plan report without service proof is also
// a typed refusal. The caller checks the invalid_grant and the cleared store separately.
fn assert_initial_invalid_grant_refusal(launched: &Launch) {
    let refusal = refusal_of(launched);
    assert!(
        matches!(
            refusal,
            AuthRefusal::NotPlanLogin(AuthKind::NoUsableLogin) | AuthRefusal::AccountNotProven
        ),
        "unexpected refusal during invalid_grant: {refusal:?}"
    );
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
    assert_initial_invalid_grant_refusal(&bad);
    assert_eq!(mock.oauth_stats().refused_refresh_tokens, 1);
    assert!(mock.requests().is_empty(), "neither run has inferred yet");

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
    assert_initial_invalid_grant_refusal(&starting);
    assert_eq!(mock.oauth_stats().refused_refresh_tokens, 1);
    assert_eq!(profile.credentials()["claudeAiOauth"]["refreshToken"], "");
    assert_eq!(mock.requests().len(), 1, "the refused launch did not infer");
    assert_eq!(starting.ledger.child_stats().unconfirmed, 0);

    let refused = session_of(&mut running)
        .send_turn("a2", "hello again")
        .await;
    assert!(
        matches!(
            refused,
            Err(BridgeError::Auth(AuthRefusal::NotPlanLogin(
                AuthKind::NoUsableLogin
            )))
        ),
        "the credential changed, was shown to the service again and no login is left: {refused:?}"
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
        "the credential file was expired, so the check's own refresh changed it again, which is never followed: {refused:?}"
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
                "claude-sonnet-5-5".to_owned(),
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
        "claude-sonnet-5-5".to_owned(),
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
    // The CLI still rewrites its config after a reply: its tree is confirmed gone first.
    session.retire().await.expect("retired");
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

    // The CLI goes on rewriting its config after the 401, and it must live until it is killed
    // below: its launch is held still while the places it writes to are scanned.
    let session = run.launched.session.as_ref().unwrap();
    let held = hold(session);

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

    let claude = tree::tree(session.host_pid().unwrap())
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
    // On macOS the child's directories are real ones (ADR 0053 D3): its HOME and TMPDIR side
    // by side, and the working directory every launch shares beside their parent.
    let area = PathBuf::from(session.child_tmp_dir())
        .parent()
        .map(Path::to_path_buf);
    for (dir, darwin) in [("work", "../work"), ("tmp", "t"), ("home", "h")] {
        let root = match &area {
            Some(area) if cfg!(target_os = "macos") => area.join(darwin),
            _ => child_root.join(dir),
        };
        let scan = scan_tree(&root, &tokens, &apparatus).unwrap_or_else(|e| panic!("{e}"));
        apparatus_seen += scan.fixtures;
        // The macOS CLI leaves the probe of its file watcher in its TMPDIR (scanned above, like
        // every file): the one file it may leave there.
        let watcher_probes = entries_under(&root)
            .iter()
            .filter(|(path, kind)| {
                cfg!(target_os = "macos")
                    && kind.is_file()
                    && path.to_string_lossy().contains("/fswatch-probe-")
            })
            .count();
        inside.push((dir, scan.files - watcher_probes, scan.symlinks, scan.hits));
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
    // Killed while it is held: it cannot have ended by itself, so the PID is still its own.
    let status = std::process::Command::new("kill")
        .args(["-9", &claude.pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    drop(held);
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
    // The end of the pipe is the bridge's: nothing of its tree is left to write once it is retired.
    run.session().retire().await.expect("retired");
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

/// What became of the child `leader`: that it stopped, or that it ended. It is left unreaped
/// either way, because a group that is held is let go by its number, and that can be another
/// group's once the leader has been reaped.
fn stopped_or_over(leader: rustix::process::Pid) -> rustix::process::WaitIdStatus {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    let options = WaitIdOptions::STOPPED | WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    rustix::io::retry_on_intr(|| waitid(WaitId::Pid(leader), options))
        .expect("the leader is an unreaped child")
        .expect("a wait that blocks tells what became of it")
}

/// A process group of this test, which writes what it reads, also without its leader: the kernel
/// hangs up a stopped group that its leader leaves orphaned, so SIGHUP is ignored in it.
struct EchoingGroup {
    leader: std::process::Child,
    input: std::process::ChildStdin,
    output: std::io::BufReader<std::process::ChildStdout>,
}

impl EchoingGroup {
    /// Returns once every process of it has run.
    fn start() -> Self {
        use std::{os::unix::process::CommandExt as _, process::Stdio};
        let mut leader = std::process::Command::new("sh")
            .args(["-c", "trap '' HUP; cat | cat"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut group = Self {
            input: leader.stdin.take().unwrap(),
            output: std::io::BufReader::new(leader.stdout.take().unwrap()),
            leader,
        };
        group.write("started\n");
        assert_eq!(group.read(), "started\n");
        group
    }

    fn write(&mut self, line: &str) {
        std::io::Write::write_all(&mut self.input, line.as_bytes()).unwrap();
    }

    fn read(&mut self) -> String {
        let mut line = String::new();
        std::io::BufRead::read_line(&mut self.output, &mut line).unwrap();
        line
    }

    fn pid(&self) -> rustix::process::Pid {
        rustix::process::Pid::from_raw(self.leader.id().try_into().unwrap()).unwrap()
    }
}

// Given: a process that has ended, one this test did not start, this test's own process, and a
//        running process group this test started
// When: each is held
// Then: the first three are refused; the group is stopped while it is held (as its parent is
//       told), and it answers what was written to it once it is let go
#[test]
fn only_a_running_launch_of_this_test_is_held_and_it_goes_on_afterwards() {
    use std::os::unix::process::CommandExt as _;
    let mut ended = std::process::Command::new("true")
        .process_group(0)
        .spawn()
        .unwrap();
    assert!(ended.wait().unwrap().success());
    for refused in [ended.id(), 1, std::process::id()] {
        let Err(why) = std::panic::catch_unwind(|| tree::Held::new(refused)) else {
            panic!("process {refused} was held");
        };
        let why = why.downcast_ref::<String>().expect("a message");
        assert!(why.contains("this process started"), "{why}");
    }

    let mut group = EchoingGroup::start();
    let held = tree::Held::new(group.leader.id());
    let status = stopped_or_over(group.pid());
    assert!(status.stopped(), "{status:?}");
    group.write("still here\n");
    drop(held);
    assert_eq!(group.read(), "still here\n");
    drop(group.input);
    assert!(group.leader.wait().unwrap().success());
}

// Given: a process group this test started, held
// When: its leader is killed all the same, and what became of it is asked for
// Then: that is its end and no stop; the leader is not reaped by it, nor by letting the group go,
//       so the group's number was its own until then
#[test]
fn a_leader_that_ends_while_it_is_held_is_reaped_only_after_the_group_was_let_go() {
    use rustix::process::{WaitId, WaitIdOptions, waitid};
    use std::os::unix::process::ExitStatusExt as _;
    let mut group = EchoingGroup::start();
    let leader = group.pid();
    let held = tree::Held::new(group.leader.id());
    group.leader.kill().unwrap();
    // The stop before the kill is still to be told of, until the leader is over.
    let over = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    rustix::io::retry_on_intr(|| waitid(WaitId::Pid(leader), over)).unwrap();

    let status = stopped_or_over(leader);
    assert!(!status.stopped() && status.killed(), "{status:?}");
    let unreaped = || waitid(WaitId::Pid(leader), over | WaitIdOptions::NOHANG);
    assert!(unreaped().unwrap().is_some());
    drop(held);
    assert!(unreaped().unwrap().is_some());
    group.write("still here\n");
    assert_eq!(group.read(), "still here\n", "the rest of the group");
    assert_eq!(group.leader.wait().unwrap().signal(), Some(9));
    assert_eq!(unreaped().unwrap_err(), rustix::io::Errno::CHILD);
}

// Given: a process this test started through another one, which tells when it is continued
// When: it is to be held; in the second round the one between ends, and is reaped, after the
//       handles were taken and before the links are read again. These are what they would be if
//       its PID had been given to another child of this test at once
// Then: the first round holds it and lets it go. The second refuses, and it was neither stopped
//       nor continued: this test no longer has a path to it
#[cfg(target_os = "linux")]
#[test]
fn a_launch_is_sent_no_signal_once_a_process_on_the_path_to_it_was_replaced() {
    use std::{
        io::{BufRead as _, Read as _, Write as _},
        process::{Command, Stdio},
    };
    const LAUNCH: &str = r#"trap 'echo continued' CONT; echo $$; read -r line; echo "$line""#;
    for replaced in [false, true] {
        let mut between = Command::new("sh")
            .args(["-c", r#"sh -c "$1"; true"#, "sh", LAUNCH])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = between.stdin.take().unwrap();
        let mut output = std::io::BufReader::new(between.stdout.take().unwrap());
        let mut root = String::new();
        output.read_line(&mut root).unwrap();
        let root: u32 = root.trim().parse().unwrap();

        let this = std::process::id();
        let links = vec![(this, 0), (between.id(), this), (root, between.id())];
        let mut reads = 0;
        let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(tree::Held::by(root, || {
                reads += 1;
                if replaced && reads == 2 {
                    between.kill().unwrap();
                    between.wait().unwrap();
                }
                links.clone()
            }));
        }));

        let mut told = String::new();
        if replaced {
            let why = held.expect_err("a process without a path to it was held");
            let why = why.downcast_ref::<String>().expect("a message");
            assert!(
                why.contains("not shown to be one this process started"),
                "{why}"
            );
            assert_eq!(reads, 2);
            input.write_all(b"undisturbed\n").unwrap();
            output.read_to_string(&mut told).unwrap();
            assert_eq!(told, "undisturbed\n");
        } else {
            held.expect("a launch of this test is held");
            drop(input);
            output.read_to_string(&mut told).unwrap();
            assert!(told.contains("continued"), "{told:?}");
        }
        assert_eq!(between.wait().unwrap().success(), !replaced);
    }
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

/// What another run of the profile does while this one waits: the service issues a new pair
/// (the previous access token stays valid there) and the official CLI writes it back by
/// replacing the file. Returns the new access token.
fn rotate_like_another_run(mock: &Mock, profile: &Profile) -> String {
    let (access, refresh) = mock.oauth_rotate_externally(true);
    let next = Profile {
        access: access.clone(),
        refresh,
        ..profile.clone()
    };
    after_the_clock_moved(&profile.dir);
    next.write_credentials("max", false);
    replace_credentials(&profile.dir);
    access
}

/// A rotation after which the service shows the credential for another organisation.
fn rotate_to_another_organisation(mock: &Mock, profile: &Profile) {
    let other = Profile {
        organization_uuid: unique("other-org-uuid"),
        ..profile.clone()
    };
    mock.oauth_profile(other.service_profile(json!(false)));
    rotate_like_another_run(mock, profile);
}

fn rand_u32() -> u32 {
    u32::from_be_bytes(uuid::Uuid::new_v4().as_bytes()[..4].try_into().unwrap())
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
            "claude-sonnet-5-5".to_owned(),
            "Offline test.".to_owned(),
            catalog(),
            ledger.clone(),
            upstream,
        ),
        Shape::Live => BridgeConfig::live(
            bundle,
            run.to_path_buf(),
            "claude-sonnet-5-5".to_owned(),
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
// macOS: a stand-in CLI cannot run under the exec allowlist (ADR 0053 D4).
#[cfg(target_os = "linux")]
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
#[cfg(target_os = "linux")]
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
            "claude-sonnet-5-5".to_owned(),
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
    for (pid, cmdline) in command_lines() {
        if cmdline.contains(&needle) {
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

/// Every process with its command line: from `/proc` on Linux, from `ps` on macOS.
fn command_lines() -> Vec<(u32, String)> {
    if cfg!(target_os = "macos") {
        let out = std::process::Command::new("ps")
            .args(["-axww", "-o", "pid=,command="])
            .output()
            .unwrap();
        assert!(out.status.success(), "ps");
        return String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| {
                let (pid, command) = line.trim_start().split_once(' ')?;
                Some((pid.parse().ok()?, command.to_owned()))
            })
            .collect();
    }
    std::fs::read_dir("/proc")
        .unwrap()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .map(|pid| {
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            (pid, String::from_utf8_lossy(&cmdline).into_owned())
        })
        .collect()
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
    session_id: String,
}

async fn watched(mock: &Mock, profile: &Profile, stub: &Path) -> Watched {
    watched_with(mock, profile, stub, catalog()).await
}

async fn watched_with(
    mock: &Mock,
    profile: &Profile,
    stub: &Path,
    tools: Vec<CatalogTool>,
) -> Watched {
    let bundle = stand_in_bundle(stub, Entry::Tee, Cli::PassThrough);
    let session_id = uuid::Uuid::new_v4().to_string();
    Watched {
        launched: Spec::new(mock, profile, profile.account())
            .bundle(bundle)
            .session_id(&session_id)
            .catalog(tools)
            .launch()
            .await,
        session_id,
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
// Then: the changed credential is shown to the service again before the first input is written,
//       which names another account: the first is the typed account refusal, the later one the
//       refusal of a stopped session; the pipe received no input frame at all; the service saw
//       no Messages request; the session's tree is gone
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
    assert_refused(&first, AuthRefusal::AccountMismatch, "first input");
    assert_eq!(
        mock.profile_bearers().last(),
        Some(&Some(b.access.clone())),
        "the service was asked about the credential that is stored now"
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

// Given: a live session that has completed a turn, and the credential file then replaced by
//        one the service shows for another organisation of the same account
// When: the next turn is handed to it
// Then: it is refused as another account (an account is the pair), the number of Messages
//       requests stays what it was, and the pipe got nothing for it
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
    rotate_to_another_organisation(&mock, &profile);
    let refused = run.session().send_turn("t2", "again").await;
    assert_refused(&refused, AuthRefusal::AccountMismatch, "second turn");
    assert_eq!(run.input_bytes(), before);
    assert_eq!(mock.requests().len(), 1);
}

// Given: live sessions, and one change at a time to the store after the first turn
// When: the next turn is handed over
// Then: a new inode (an atomic replacement), the same inode rewritten with another size, and the
//       same inode rewritten with the same bytes later are each a new version of the credential:
//       it is shown to the service once more (one more profile lookup) before the turn goes
//       through; the lock directory and its owner file appearing are not, and the turn goes
//       through with no lookup at all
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
        assert!(result.is_ok(), "{change}: {result:?}");
        until(session_of(&mut launched), |f| {
            matches!(f, BridgeFrame::TurnResult { .. })
        })
        .await;
        assert_eq!(mock.requests().len(), 2, "{change}");
        let lookups = if change == "lock appears" { 1 } else { 2 };
        assert_eq!(mock.profile_bearers().len(), lookups, "{change}");
    }
}

// Given: a started session whose stored credential file is replaced while a refresh is going on
//        (an expired profile), with the stand-in that counts the starts of Claude Code
// When: the launch is made once for a profile that is fresh, once for one that needs a refresh,
//       and once for one whose file is replaced at each CLI start
// Then: the fresh profile starts Claude Code once; the refreshing one starts it twice (the first
//       attempt is gone before the second one is made, and the new proof is the new
//       credential's) and no Messages request was made before the ready of the second; a
//       second change stops the launch after the second attempt with the typed refusal
// macOS: a stand-in CLI cannot run under the exec allowlist (ADR 0053 D4).
#[cfg(target_os = "linux")]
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
    assert_eq!(resident_trees(), 1);
    drop(run);

    // A refresh during the start: two starts, the second with the rotated credential.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", true);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    assert_eq!(cli_starts(&run_config(&run.launched)).len(), 2);
    assert_eq!(
        resident_trees(),
        1,
        "the repeated start is one tree: the second attempt took the first one's count"
    );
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
    drop(run);
    assert_eq!(resident_trees(), 0, "a dropped session returns its count");

    // The CLI wrapper runs after the host sampled this attempt's generation. Replace the
    // credential exactly once there, before the real CLI runs and the host receives ready.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let bundle = stand_in_bundle(stub.path(), Entry::Tee, Cli::ReplaceCredential);
    let run = Spec::new(&mock, &profile, profile.account())
        .bundle(bundle)
        .launch()
        .await;
    assert_eq!(refusal_of(&run), AuthRefusal::CredentialGenerationChanged);
    assert_eq!(
        cli_starts(&run_config(&run)).len(),
        2,
        "never a third start"
    );
    assert_eq!(mock.requests().len(), 0);
    assert_eq!(
        resident_trees(),
        0,
        "a refused launch holds no place once its trees are gone"
    );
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
//        credential file to one the service shows for another organisation
// When: a queued user input is handed over (one test), or the tool result (the other)
// Then: it is refused as another account; not a byte of that stream reached the pipe; the
//       number of Messages requests is the one of the tool call; the call is still pending (it
//       was not answered and not turned into an error result); and the session writes nothing
//       more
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
    rotate_to_another_organisation(&mock, &profile);
    let refused = run.session().queue_input("q1", "one more thing").await;
    assert_refused(&refused, AuthRefusal::AccountMismatch, "queued input");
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
    rotate_to_another_organisation(&mock, &profile);
    let answer = vec![ToolContent::Text {
        text: "contents".to_owned(),
    }];
    let refused = run.session().reply_tool(&call, answer.clone(), false).await;
    assert_refused(&refused, AuthRefusal::AccountMismatch, "tool result");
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
        "claude-sonnet-5-5".to_owned(),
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

// ---- stage 2, W0: the fixed fixture on the wire ----------------------------------------------

/// The request body without its `cache_control` markers.
fn without_cache_control(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "cache_control")
                .map(|(key, inner)| (key.clone(), without_cache_control(inner)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(without_cache_control).collect()),
        other => other.clone(),
    }
}

/// Where `cache_control` sits in a request, as `system[1]`, `tools[0]`, `messages[2].content[1]`.
fn cache_control_positions(body: &Value) -> Vec<(String, Value)> {
    let mut found = Vec::new();
    for (key, items) in [("system", &body["system"]), ("tools", &body["tools"])] {
        for (index, item) in items.as_array().into_iter().flatten().enumerate() {
            if !item["cache_control"].is_null() {
                found.push((format!("{key}[{index}]"), item["cache_control"].clone()));
            }
        }
    }
    for (m, message) in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        for (c, block) in message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            if !block["cache_control"].is_null() {
                found.push((
                    format!("messages[{m}].content[{c}]"),
                    block["cache_control"].clone(),
                ));
            }
        }
    }
    found
}

/// The pair without the account's email reminder when only one of the two first requests opens
/// its first message with it. On macOS the pinned CLI sometimes sends a session's first request
/// without it; the owner chose to ignore exactly that block here, not to make the bridge wait.
/// Any other block, or the reminder for another email, is left as sent.
fn without_a_lone_email_reminder(a: &Value, b: &Value, email: &str) -> (Value, Value) {
    let opens_with_it = |body: &Value| {
        mock::email_reminder_address(&body["messages"][0]["content"][0]) == Some(email)
    };
    let (mut a, mut b) = (a.clone(), b.clone());
    if opens_with_it(&a) != opens_with_it(&b) {
        let reminded = if opens_with_it(&a) { &mut a } else { &mut b };
        reminded["messages"][0]["content"]
            .as_array_mut()
            .unwrap()
            .remove(0);
    }
    (a, b)
}

/// The sorted paths where the two first requests differ, and the index of A's last block of its
/// first message (the one that holds the markers).
fn first_pair_differences(a: &Value, b: &Value) -> (Vec<String>, usize) {
    let mut differing = Vec::new();
    mock::paths_that_differ("", a, b, &mut differing);
    differing.sort();
    let last_block = a["messages"][0]["content"].as_array().unwrap().len() - 1;
    (differing, last_block)
}

fn expected_first_pair_differences(last_block: usize) -> Vec<String> {
    let mut expected = vec![
        ".metadata.user_id".to_owned(),
        ".system[0].text".to_owned(),
        format!(".messages[0].content[{last_block}].text"),
    ];
    expected.sort();
    expected
}

// Given: two first requests of the fixture pair as the CLI writes them, with the account's email
//        reminder and one other reminder before the markers
// When: one of them lacks the email reminder, or the two differ in something else
// Then: only a lone email reminder for the profile's own email is ignored; another email, a
//       changed reminder text, a missing other reminder or an extra field still differ
#[test]
fn only_a_lone_email_reminder_is_ignored_in_the_fixture_pair() {
    let email = "user-1@example.invalid";
    let other = json!({"type": "text", "text": "<system-reminder>\nother\n</system-reminder>\n"});
    let request = |reminders: Vec<Value>, markers: &str, billing: &str| {
        let mut content = reminders;
        content.push(json!({"type": "text", "text": markers}));
        json!({
            "system": [{"type": "text", "text": billing}, {"type": "text", "text": "instructions"}],
            "messages": [{"role": "user", "content": content}],
            "metadata": {"user_id": billing},
        })
    };
    let judged = |a: &Value, b: &Value| {
        let (a, b) = without_a_lone_email_reminder(a, b, email);
        let (differing, last_block) = first_pair_differences(&a, &b);
        differing == expected_first_pair_differences(last_block)
    };
    let reminded = |email: &str| vec![mock::email_reminder(email), other.clone()];
    let a = request(reminded(email), "marker: a", "billing a");
    let plain_a = request(vec![other.clone()], "marker: a", "billing a");

    assert!(judged(
        &a,
        &request(reminded(email), "marker: b", "billing b")
    ));
    assert!(judged(
        &a,
        &request(vec![other.clone()], "marker: b", "billing b")
    ));
    assert!(judged(
        &plain_a,
        &request(reminded(email), "marker: b", "billing b")
    ));

    let mut changed = mock::email_reminder(email);
    changed["text"] = changed["text"]
        .as_str()
        .unwrap()
        .replace("private", "public")
        .into();
    let mut extra_field = mock::email_reminder(email);
    extra_field["cache_control"] = json!({"type": "ephemeral"});
    for b in [
        request(reminded("user-2@example.invalid"), "marker: b", "billing b"),
        request(
            vec![
                json!({"type": "text", "text": "<system-reminder>\nchanged\n</system-reminder>\n"}),
            ],
            "marker: b",
            "billing b",
        ),
        request(vec![changed, other.clone()], "marker: b", "billing b"),
        request(vec![extra_field, other.clone()], "marker: b", "billing b"),
        request(vec![mock::email_reminder(email)], "marker: b", "billing b"),
        request(vec![], "marker: b", "billing b"),
        request(vec![other.clone(), other.clone()], "marker: b", "billing b"),
    ] {
        assert!(!judged(&a, &b), "{b}");
        assert!(!judged(&plain_a, &b), "{b}");
    }
}

// Given: two live sessions of one dedicated profile, started by the product launcher with the
//        pinned CLI, and the fixed fixture (the same two marker lines in the other order, then
//        the same body)
// When: each session runs its first input and then an ordinary follow-up
// Then: the first requests differ in the CLI's billing header, the block that holds the markers
//       and the metadata only (the account's email reminder is not counted when only one
//       session sent it); instructions, tools and every other reminder are the same; a
//       session's first message stays what it was in its follow-up; and `cache_control` sits
//       where the product puts it: the two system blocks and the last block of the last
//       message, none inside the fixture
#[tokio::test(flavor = "multi_thread")]
async fn the_fixture_pair_differs_on_the_wire_only_in_the_billing_header_the_markers_and_metadata()
{
    use providers::provider::claude_agent_sdk::measure::fixture::{
        FOLLOW_UP, PRIMARY, Side, first_input,
    };
    let mock = Mock::start().await;
    mock.user_strings_as_text_blocks();
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let mut a = launch(&mock, &profile, profile.account()).await;
    let mut b = launch(&mock, &profile, profile.account()).await;
    run_turn(session_of(&mut a), "a1", &first_input(Side::A, PRIMARY)).await;
    run_turn(session_of(&mut b), "b1", &first_input(Side::B, PRIMARY)).await;
    run_turn(session_of(&mut a), "a2", FOLLOW_UP).await;
    run_turn(session_of(&mut b), "b2", FOLLOW_UP).await;
    let requests = mock.requests();
    assert_eq!(requests.len(), 4, "one request per turn, nothing else");
    let body = |index: usize| requests[index].body.clone();
    let (a1, b1, a2, b2) = (body(0), body(1), body(2), body(3));

    // The first requests of the two sessions.
    let (pair_a, pair_b) = without_a_lone_email_reminder(&a1, &b1, &profile.email);
    let (differing, last_block) = first_pair_differences(&pair_a, &pair_b);
    let expected = expected_first_pair_differences(last_block);
    let heads = |body: &Value| -> Vec<String> {
        body["messages"][0]["content"]
            .as_array()
            .map(|blocks| {
                blocks
                    .iter()
                    .map(|block| {
                        let text = block["text"].as_str().unwrap_or_default();
                        format!(
                            "{}:{}",
                            text.len(),
                            text.chars().take(80).collect::<String>().replace('\n', "|")
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    assert_eq!(
        differing,
        expected,
        "only the billing header, the markers and the metadata differ; first blocks a1 {:?} b1 {:?}",
        heads(&a1),
        heads(&b1)
    );
    let text_of = |body: &Value| {
        body["messages"][0]["content"][last_block]["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        text_of(&pair_a),
        first_input(Side::A, PRIMARY),
        "the input as the host sent it"
    );
    assert_eq!(text_of(&pair_b), first_input(Side::B, PRIMARY));
    assert!(
        pair_a["system"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("x-anthropic-billing-header:")
    );
    assert_eq!(
        pair_a["system"].as_array().unwrap()[1..],
        pair_b["system"].as_array().unwrap()[1..],
        "the host's instructions"
    );
    assert_eq!(pair_a["tools"], pair_b["tools"], "the catalog, in order");
    assert_eq!(
        pair_a["messages"][0]["content"].as_array().unwrap()[..last_block],
        pair_b["messages"][0]["content"].as_array().unwrap()[..last_block],
        "every reminder is the same, the account's email included"
    );

    // A follow-up keeps the session's first message as it was.
    for (first, follow, side) in [(&a1, &a2, "A"), (&b1, &b2, "B")] {
        assert_eq!(
            without_cache_control(&first["messages"][0]),
            without_cache_control(&follow["messages"][0]),
            "{side}: the first message of the follow-up is the first message of the session"
        );
        assert_eq!(
            first["system"].as_array().unwrap()[1..],
            follow["system"].as_array().unwrap()[1..],
            "{side}: instructions"
        );
        assert_eq!(first["tools"], follow["tools"], "{side}: catalog");
        // The CLI's own `role: "system"` entry (the 5.x models) is not the host's conversation.
        let messages: Vec<&Value> = follow["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] != "system")
            .collect();
        assert_eq!(
            messages.len(),
            3,
            "{side}: first input, the answer, the follow-up"
        );
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(
            messages[2]["content"].as_array().unwrap().last().unwrap()["text"],
            FOLLOW_UP,
            "{side}: the follow-up is what the host sent"
        );
    }

    // The cache boundaries are the product's own: the two system blocks and the last block of
    // the last message. None is inside the first message of a follow-up, none is on a tool.
    let one_hour = json!({"type": "ephemeral", "ttl": "1h"});
    for (name, request) in [("A1", &a1), ("B1", &b1), ("A2", &a2), ("B2", &b2)] {
        let messages = request["messages"].as_array().unwrap();
        let last_message = messages.len() - 1;
        let last = messages[last_message]["content"].as_array().unwrap().len() - 1;
        assert_eq!(
            cache_control_positions(request),
            vec![
                ("system[1]".to_owned(), one_hour.clone()),
                ("system[2]".to_owned(), one_hour.clone()),
                (
                    format!("messages[{last_message}].content[{last}]"),
                    one_hour.clone()
                ),
            ],
            "{name}"
        );
    }
}

// ---- #1607: a normal rotation of the credential is shown again, not a stop ------------------

fn arrival(kind: Arrival, bearer: &str) -> (Arrival, Option<String>) {
    (kind, Some(bearer.to_owned()))
}

fn input_streams(run: &Watched) -> usize {
    String::from_utf8_lossy(&run.input_bytes())
        .matches("input_begin")
        .count()
}

/// After `kill`, the ledger holds nothing that is not confirmed gone, and no area of a check is
/// left below the run's.
async fn assert_nothing_left(run: &mut Watched) {
    run.session().kill().await.unwrap();
    let stats = run.launched.ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true)
    );
    assert!(!run_root(&run.launched).join("v").exists());
}

/// What a check of a changed credential must leave alone on the wire, compared between two
/// requests of one run by their contents (not by usage figures): the SDK session, the
/// conversation already sent as the start of the later request, the ordered MCP catalog as the
/// host declared it, and the instructions. The input-derived cache of the mock must then
/// reuse everything the earlier request carried.
fn assert_wire_preserved(earlier: &Recorded, later: &Recorded, session_id: &str, what: &str) {
    assert_wire_preserved_for(earlier, later, session_id, &catalog(), what);
}

/// The tools of a request as the host declared them, in the order the pinned CLI sends them:
/// each position holds a declared tool's full MCP name, description and schema, and the
/// positions are sorted by the full name. Claude Code (2.1.329 measured, and the pinned 2.1.355
/// by this check) sends MCP tools in name order (measured on 2.1.329: tools declared
/// `zeta_lookup`, `alpha_read` reach the service as `alpha_read`, `zeta_lookup`; the bridge's
/// `mcp.mjs` keeps the declared order). The order is
/// a fixed conversion that was there before any check of a credential, and it is stable, so a
/// prefix that was sent stays one. What is checked here is that it is that order, position by
/// position (not a set), at every request.
fn assert_declared_catalog(request: &Recorded, declared: &[CatalogTool], what: &str) {
    let tools = request.body["tools"].as_array().unwrap();
    let wire: Vec<_> = tools
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap().to_owned(),
                tool["description"].clone(),
                tool["input_schema"].clone(),
            )
        })
        .collect();
    let expected: Vec<_> = declared
        .iter()
        .map(|tool| {
            (
                format!("mcp__evorch__{}", tool.name),
                json!(tool.description),
                tool.input_schema.clone(),
            )
        })
        .collect();
    let mut expected = expected;
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(wire, expected, "{what}: the catalog, in name order");
}

fn assert_wire_preserved_for(
    earlier: &Recorded,
    later: &Recorded,
    session_id: &str,
    declared: &[CatalogTool],
    what: &str,
) {
    let (e, l) = (&earlier.body, &later.body);

    for body in [e, l] {
        let user = body["metadata"]["user_id"].as_str().unwrap_or_default();
        assert!(
            user.contains(session_id),
            "{what}: the SDK session is the run's own"
        );
    }
    // The CLI moves its cache marker to the end of each new request, so it is left out of the
    // comparison of what was sent.
    let (sent, now) = (
        without_cache_control(&e["messages"]),
        without_cache_control(&l["messages"]),
    );
    let (sent, now) = (sent.as_array().unwrap(), now.as_array().unwrap());
    assert!(
        now.len() > sent.len() && now[..sent.len()] == sent[..],
        "{what}: the conversation already sent is the start of the next request"
    );
    assert_declared_catalog(earlier, declared, what);
    assert_declared_catalog(later, declared, what);
    assert_eq!(
        e["tools"], l["tools"],
        "{what}: the catalog is the one sent before"
    );
    assert_eq!(
        e["system"].as_array().unwrap()[1..],
        l["system"].as_array().unwrap()[1..],
        "{what}: the instructions are the ones sent before (the billing header apart)"
    );
    assert!(
        later.cached_bytes + 32 * BYTES_PER_TOKEN >= earlier.prompt_bytes,
        "{what}: the earlier request's input was reused only {}/{} bytes",
        later.cached_bytes,
        earlier.prompt_bytes
    );
}

// Given: a live session whose credential another run of the profile then rotates (a new access
//        and refresh token; the previous access token is still valid at the service)
// When: the next turn is handed over, and then one more
// Then: before the turn is written the changed credential is shown to the service once more
//       with its own bearer; the account is the bound one, so the turn is written as given and
//       the next Messages request carries the rotated bearer (not the old one, which the service
//       would still have accepted); the turn after that costs no further lookup; nothing was
//       refused, no refresh token was posted, and nothing of the check is left. The host
//       declares two differently named tools in an order that is not the alphabetical one, and
//       each of the three requests carries them in the name order the pinned CLI sends, the
//       same array each time: full MCP names, descriptions and schemas, position by position
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_rotated_by_another_run_is_shown_again_and_the_run_goes_on() {
    let tool = |name: &str, property: &str| CatalogTool {
        name: name.to_owned(),
        description: format!("Host tool {name}."),
        input_schema: json!({"type":"object","properties":{property:{"type":"string"}},"required":[property]}),
    };
    let declared = vec![tool("zeta_lookup", "query"), tool("alpha_read", "path")];
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched_with(&mock, &profile, stub.path(), declared.clone()).await;
    let old = profile.access.clone();
    let frames = run_turn(run.session(), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    assert_declared_catalog(&mock.requests()[0], &declared, "t1");

    let new = rotate_like_another_run(&mock, &profile);
    let frames = run_turn(run.session(), "t2", "hello again").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(
        mock.arrivals(),
        vec![
            arrival(Arrival::Profile, &old),
            arrival(Arrival::Messages, &old),
            arrival(Arrival::Profile, &new),
            arrival(Arrival::Messages, &new),
        ]
    );

    let frames = run_turn(run.session(), "t3", "and once more").await;
    assert!(reply_of(&frames).starts_with("Mock reply"));
    let arrivals = mock.arrivals();
    assert_eq!(arrivals[4..], [arrival(Arrival::Messages, &new)]);
    let stats = mock.oauth_stats();
    assert_eq!(
        (
            stats.grants,
            stats.refused_refresh_tokens,
            stats.unauthorized_messages
        ),
        (1, 0, 0)
    );
    assert_eq!(mock.refresh_posts(), 0);
    assert_eq!(input_streams(&run), 3);
    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    for (index, request) in requests.iter().enumerate() {
        assert_declared_catalog(request, &declared, &format!("t{}", index + 1));
    }
    assert!(
        requests
            .windows(2)
            .all(|pair| pair[0].body["tools"] == pair[1].body["tools"]),
        "the catalog is the same array at t1, t2 and t3"
    );
    let id = run.session_id.clone();
    assert_wire_preserved_for(
        &requests[0],
        &requests[1],
        &id,
        &declared,
        "across the check",
    );
    assert_wire_preserved_for(
        &requests[1],
        &requests[2],
        &id,
        &declared,
        "the turn after it",
    );
    assert_nothing_left(&mut run).await;
}

// Given: a live session whose credential another run then rotates, and a credential re-check
//        whose launched Claude Code reports unusable effort data (the report is replaced, the
//        way a damaged or missing one would arrive)
// When: the next turn is handed over, which makes the re-check run
// Then: the re-check is not judged by its effort data (it is no inference launch): the changed
//       credential is shown to the service again and the turn is served with the rotated bearer
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_recheck_is_not_refused_for_its_effort_data() {
    use providers::provider::claude_agent_sdk::{
        EffortOverrideTarget, override_ready_efforts_for_tests,
    };
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let old = profile.access.clone();
    run_turn(run.session(), "t1", "hello").await;
    let _unusable = override_ready_efforts_for_tests(
        EffortOverrideTarget::Reverify(String::new()),
        vec![Some(json!({"not": "a report"}))],
    );

    let new = rotate_like_another_run(&mock, &profile);
    let frames = run_turn(run.session(), "t2", "hello again").await;

    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(
        mock.arrivals(),
        vec![
            arrival(Arrival::Profile, &old),
            arrival(Arrival::Messages, &old),
            arrival(Arrival::Profile, &new),
            arrival(Arrival::Messages, &new),
        ]
    );
    assert_nothing_left(&mut run).await;
}

// Given: a live session that refreshed its own credential while a turn was served (the service
//        refused the aged access token), and then the next turn
// When: it is handed over
// Then: the rotated credential is shown to the service with its own bearer before the turn is
//       written, and the turn is served with that bearer
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_the_session_refreshed_itself_is_shown_again_for_the_next_input() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    run_turn(run.session(), "t1", "hello").await;
    mock.oauth_access_expired();
    let frames = run_turn(run.session(), "t2", "hello again").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(mock.oauth_stats().grants, 1, "the session refreshed itself");
    let rotated = mock.oauth_stats().access;
    let seen = mock.arrivals().len();
    let frames = run_turn(run.session(), "t3", "and now?").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(
        mock.arrivals()[seen..],
        [
            arrival(Arrival::Profile, &rotated),
            arrival(Arrival::Messages, &rotated)
        ]
    );
    assert_eq!(mock.oauth_stats().refused_refresh_tokens, 0);
    assert_nothing_left(&mut run).await;
}

// Given: two live sessions of one profile, each with a turn behind it, and the credential then
//        rotated once (by whichever of the runs refreshed first)
// When: both are handed their next turn at the same time
// Then: each shows the rotated credential to the service for itself and is served with it; the
//       conversations are not mixed (each request carries the text of its own run); the refresh
//       token that was spent is never posted again
#[tokio::test(flavor = "multi_thread")]
async fn two_runs_of_one_profile_each_follow_one_rotation() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let (stub_a, stub_b) = (private_dir(), private_dir());
    let mut a = watched(&mock, &profile, stub_a.path()).await;
    let mut b = watched(&mock, &profile, stub_b.path()).await;
    let old = profile.access.clone();
    run_turn(a.session(), "a1", "alpha one").await;
    run_turn(b.session(), "b1", "beta one").await;

    let new = rotate_like_another_run(&mock, &profile);
    let (frames_a, frames_b) = tokio::join!(
        run_turn(a.session(), "a2", "alpha two"),
        run_turn(b.session(), "b2", "beta two")
    );
    assert!(reply_of(&frames_a).starts_with("Mock reply"));
    assert!(reply_of(&frames_b).starts_with("Mock reply"));

    let arrivals = mock.arrivals();
    let lookups: Vec<_> = arrivals
        .iter()
        .filter(|(kind, _)| *kind == Arrival::Profile)
        .collect();
    assert_eq!(lookups.len(), 4, "two starts and one check for each run");
    assert!(
        lookups[2..]
            .iter()
            .all(|(_, bearer)| bearer.as_deref() == Some(new.as_str()))
    );
    let sent: Vec<_> = arrivals
        .iter()
        .filter(|(kind, _)| *kind == Arrival::Messages)
        .collect();
    assert_eq!(sent.len(), 4);
    assert!(
        sent[..2]
            .iter()
            .all(|(_, bearer)| bearer.as_deref() == Some(old.as_str()))
    );
    assert!(
        sent[2..]
            .iter()
            .all(|(_, bearer)| bearer.as_deref() == Some(new.as_str()))
    );
    let mut texts: Vec<_> = mock.requests()[2..]
        .iter()
        .map(|request| request.last_user_text.clone())
        .collect();
    texts.sort();
    assert!(
        texts[0].ends_with("alpha two") && texts[1].ends_with("beta two"),
        "each request carries the text of its own run: {texts:?}"
    );
    let stats = mock.oauth_stats();
    assert_eq!(
        (
            stats.grants,
            stats.refused_refresh_tokens,
            stats.unauthorized_messages
        ),
        (1, 0, 0)
    );
    assert_eq!(mock.refresh_posts(), 0);
    assert_nothing_left(&mut a).await;
    assert_nothing_left(&mut b).await;
}

// Given: two live sessions of one profile on a full table (the limit equals the sessions that
//        run), whose credential is rotated, and the service holds the first lookup
// When: both are handed an input, so that both want to check the credential
// Then: the check runs although the table is full, takes no place of the limit (a session that
//       is the last one to fit is still admitted while the check runs, and a full table still
//       refuses one more), the two checks never run at once, and neither session is stopped
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_check_has_its_own_slot_and_runs_on_a_full_table() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let (stub_a, stub_b) = (private_dir(), private_dir());
    let mut a = watched(&mock, &profile, stub_a.path()).await;
    let mut b = watched(&mock, &profile, stub_b.path()).await;
    run_turn(a.session(), "a1", "alpha one").await;
    run_turn(b.session(), "b1", "beta one").await;
    assert_eq!(resident_trees(), 2);
    admit_under(2).expect_err("the table of two is full");

    let new = rotate_like_another_run(&mock, &profile);
    mock.oauth_hold_profile();
    let while_a_check_runs = async {
        // Two lookups of the starts, and the first check's: the check process is alive and held.
        mock.wait_profile_received(3).await;
        assert_eq!(resident_trees(), 2, "a check is not counted in the limit");
        admit_under(2).expect_err("the table is still full");
        let last =
            admit_under(3).expect("a running check does not take the place of the next session");
        assert_eq!(resident_trees(), 3);
        drop(last);
        mock.oauth_release_profile();
    };
    let (frames_a, frames_b, ()) = tokio::join!(
        run_turn(a.session(), "a2", "alpha two"),
        run_turn(b.session(), "b2", "beta two"),
        while_a_check_runs
    );
    assert!(
        reply_of(&frames_a).starts_with("Mock reply"),
        "{frames_a:#?}"
    );
    assert!(
        reply_of(&frames_b).starts_with("Mock reply"),
        "{frames_b:#?}"
    );

    assert_eq!(credential_check_peak(), 1, "only one check ran at a time");
    let lookups = mock.profile_bearers();
    assert_eq!(lookups.len(), 4, "two starts and one check for each run");
    assert!(
        lookups[2..]
            .iter()
            .all(|bearer| bearer.as_deref() == Some(new.as_str()))
    );
    assert_eq!(resident_trees(), 2, "both sessions are still resident");
    run_turn(a.session(), "a3", "alpha three").await;
    assert_nothing_left(&mut a).await;
    assert_nothing_left(&mut b).await;
}

fn admit_under(limit: u32) -> Result<ResidentPermit, ResidentFull> {
    set_max_resident_sessions(limit);
    ResidentPermit::admit()
}

use providers::ProviderClient as _;

fn reply_text(response: &providers::ChatResponse) -> String {
    response
        .message
        .content
        .iter()
        .filter_map(|block| match block {
            providers::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

// Given: a limit of 2, one live session (the product client, a synthetic profile) whose
//        credential is rotated, and the service holding the lookup of its credential check, so
//        that the check's process tree is alive
// When: while the lookup is held, another run starts through the product client's ordinary
//       path (an offline profile with a stand-in service of its own, so the hold does not reach
//       it), and then a third run asks for a session
// Then: the second session, the N-th, starts, answers and is counted (2); the third is refused
//       with "2 of 2" because the table is full, not because of the check; after the hold is
//       released the first session's turn is served with the rotated credential, and the checks
//       never ran at once
#[tokio::test(flavor = "multi_thread")]
async fn the_last_place_is_given_to_a_new_session_while_a_credential_check_runs() {
    let rig = live_rig::LiveRig::new().await;
    set_max_resident_sessions(2);
    let other_mock = Mock::start().await;
    let other_dir = private_dir();
    let ca = other_dir.path().join("ca.pem");
    std::fs::write(&ca, &other_mock.ca_pem).unwrap();
    let other = providers::provider::claude_agent_sdk::ClaudeAgentSdkClient::new(
        providers::provider::claude_agent_sdk::SdkSettings {
            profile: "claude-offline".into(),
            account_id: providers::provider::claude_agent_sdk::OFFLINE_ACCOUNT_ID.into(),
            models: vec![live_rig::MODEL.into()],
            bundle_dir: rig.settings.bundle_dir.clone(),
            launch: providers::provider::claude_agent_sdk::SdkLaunch::Offline {
                addr: other_mock.addr,
                ca,
            },
        },
        None,
    );
    let other_auth =
        providers::ProviderAuth::new(providers::provider::claude_agent_sdk::OFFLINE_ACCOUNT_ID);
    let user = |text: &str| live_rig::LiveRig::text(providers::Role::User, text);

    let first = rig.send("limit-live", &[user("one")]).await.unwrap();
    assert_eq!(resident_trees(), 1);
    let new = rotate_like_another_run(&rig.mock, &rig.profile);
    rig.mock.oauth_hold_profile();

    let conversation = [user("one"), first.message.clone(), user("two")];
    let served = rig.send("limit-live", &conversation);
    let while_the_check_is_held = async {
        // The lookup of the start and the check's: the check's process tree exists and waits.
        rig.mock.wait_profile_received(2).await;
        assert_eq!(resident_trees(), 1, "the check is not counted in the limit");
        let reply = other
            .send(
                &other_auth,
                &live_rig::LiveRig::request("limit-other", &[user("hello")]),
            )
            .await
            .expect("the N-th session starts while the check runs");
        assert!(reply_text(&reply).starts_with("Mock reply"), "{reply:?}");
        assert_eq!(resident_trees(), 2, "the second session is resident");
        let refused = other
            .send(
                &other_auth,
                &live_rig::LiveRig::request("limit-third", &[user("hello")]),
            )
            .await
            .expect_err("the table is full");
        assert!(
            refused.to_string().contains("2 of 2 resident SDK sessions"),
            "{refused}"
        );
        rig.mock.oauth_release_profile();
    };
    let (second, ()) = tokio::join!(served, while_the_check_is_held);
    let second = second.expect("the first session's turn is served");
    assert!(reply_text(&second).starts_with("Mock reply"), "{second:?}");
    assert_eq!(credential_check_peak(), 1);
    assert_eq!(resident_trees(), 2);
    let lookups = rig.mock.profile_bearers();
    assert_eq!(lookups.len(), 2, "the start and one check");
    assert_eq!(lookups[1].as_deref(), Some(new.as_str()));
}

// Given: a live session whose credential is rotated while it waits, at each place an input is
//        handed over: the first input, a queued input, and the answers of a batch of two calls

// When: the input is handed over
// Then: the rotated credential is shown to the service once, before the input is written; what
//       was written is what was given (the call IDs, the texts, their order and their count);
//       every Messages request from then on carries the rotated bearer; the second answer of the
//       batch costs no further lookup
#[tokio::test(flavor = "multi_thread")]
async fn a_rotation_is_followed_wherever_an_input_is_handed_over() {
    // The first input.
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let old = profile.access.clone();
    let new = rotate_like_another_run(&mock, &profile);
    let frames = run_turn(run.session(), "t1", "hello").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(
        mock.arrivals(),
        vec![
            arrival(Arrival::Profile, &old),
            arrival(Arrival::Profile, &new),
            arrival(Arrival::Messages, &new),
        ],
        "first input"
    );
    assert_nothing_left(&mut run).await;

    // A queued input, while a call waits.
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let old = profile.access.clone();
    let call = tool_call_waiting(&mut run).await;
    let new = rotate_like_another_run(&mock, &profile);
    run.session()
        .queue_input("q1", "one more thing")
        .await
        .unwrap();
    assert_eq!(
        mock.arrivals(),
        vec![
            arrival(Arrival::Profile, &old),
            arrival(Arrival::Messages, &old),
            arrival(Arrival::Profile, &new),
        ],
        "queued input"
    );
    let answer = vec![ToolContent::Text {
        text: "contents".to_owned(),
    }];
    run.session()
        .reply_tool(&call, answer, false)
        .await
        .unwrap();
    until(run.session(), |f| {
        matches!(f, BridgeFrame::TurnResult { .. })
    })
    .await;
    let after = mock.arrivals();
    assert_eq!(after.len(), 4, "queued input: no further lookup");
    assert_eq!(after[3], arrival(Arrival::Messages, &new));
    assert!(
        mock.requests()[1]
            .body
            .to_string()
            .contains("one more thing"),
        "the queued input reached the model"
    );
    let requests = mock.requests();
    let id = run.session_id.clone();
    assert_wire_preserved(&requests[0], &requests[1], &id, "queued input");
    assert_nothing_left(&mut run).await;

    // The answers of a batch of two calls.
    let mock = Mock::start().await;
    mock.separate_cli_system_entries();
    mock.user_strings_as_text_blocks();
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    let old = profile.access.clone();
    run.session()
        .send_turn("t1", r#"[call-two:read_file:{"path":"a.txt"}]"#)
        .await
        .unwrap();
    let mut answered = Vec::new();
    let mut new = None;
    for text in ["first answer", "second answer"] {
        let frames = until(run.session(), |f| matches!(f, BridgeFrame::ToolCall { .. })).await;
        let Some(BridgeFrame::ToolCall { call_id, .. }) = frames.last() else {
            panic!("no call: {frames:#?}")
        };
        if new.is_none() {
            new = Some(rotate_like_another_run(&mock, &profile));
        }
        let answer = vec![ToolContent::Text {
            text: text.to_owned(),
        }];
        run.session()
            .reply_tool(call_id, answer, false)
            .await
            .unwrap();
        answered.push((call_id.clone(), text.to_owned()));
    }
    until(run.session(), |f| {
        matches!(f, BridgeFrame::TurnResult { .. })
    })
    .await;
    let new = new.unwrap();
    assert_eq!(
        mock.arrivals(),
        vec![
            arrival(Arrival::Profile, &old),
            arrival(Arrival::Messages, &old),
            arrival(Arrival::Profile, &new),
            arrival(Arrival::Messages, &new),
        ],
        "batch"
    );
    let seen: Vec<_> = mock.requests()[1]
        .tool_results
        .iter()
        .map(|result| result.id.clone())
        .collect();
    let ids: Vec<_> = answered.iter().map(|(id, _)| id.clone()).collect();
    assert_eq!(seen, ids, "ids, order and count are unchanged");
    let requests = mock.requests();
    let id = run.session_id.clone();
    assert_wire_preserved(&requests[0], &requests[1], &id, "tool results");
    for (result, (_, text)) in requests[1].tool_results.iter().zip(&answered) {
        assert!(
            result.text.starts_with(text.as_str()) && !result.is_error,
            "the answer's text is unchanged: {result:?}"
        );
    }
    assert_nothing_left(&mut run).await;
}

// Given: a live session of a profile whose credential another run then rotates, and a change
//        that the check cannot accept: another account, a pair that is another organisation,
//        Extra Usage shown on, a sign-in that is not a plan login, a service that shows
//        nothing for the credential, and a credential that changes once more while it is
//        being checked
// When: the next input is handed over, and another one
// Then: the input is the typed refusal of its kind; not a byte of it reached the pipe; no
//       Messages request was made for it; the later input is refused as that of a stopped
//       session; no process is left; a session of another profile that was already running
//       answers its next turn; and a run of another profile started afterwards goes on
#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_credential_that_cannot_be_accepted_stops_that_run_only() {
    let cases = [
        "another account",
        "another organisation",
        "overflow shown",
        "not a plan login",
        "nothing shown",
        "changed again while checked",
    ];
    for case in cases {
        let mock = Mock::start().await;
        let root = private_dir();
        let profile = Profile::create(root.path(), "max", false);
        profile.serve(&mock);
        let stub = private_dir();
        let mut run = watched(&mock, &profile, stub.path()).await;
        run_turn(run.session(), "t1", "hello").await;
        // A session of another profile (its own service, root and profile) that was already
        // running, with a turn behind it, before the refusal.
        let unrelated_mock = Mock::start().await;
        let unrelated_root = private_dir();
        let unrelated_profile = Profile::create(unrelated_root.path(), "max", false);
        unrelated_profile.serve(&unrelated_mock);
        let mut unrelated = launch(
            &unrelated_mock,
            &unrelated_profile,
            unrelated_profile.account(),
        )
        .await;
        let frames = run_turn(session_of(&mut unrelated), "u1", "hello").await;
        assert!(reply_of(&frames).starts_with("Mock reply"), "{case}");
        let before = run.input_bytes();
        let others = Profile {
            account_uuid: unique("another-account-uuid"),
            ..profile.clone()
        };
        let expected = match case {
            "another account" => {
                mock.oauth_profile(others.service_profile(json!(false)));
                rotate_like_another_run(&mock, &profile);
                AuthRefusal::AccountMismatch
            }
            "another organisation" => {
                rotate_to_another_organisation(&mock, &profile);
                AuthRefusal::AccountMismatch
            }
            "overflow shown" => {
                mock.oauth_profile(profile.service_profile(json!(true)));
                rotate_like_another_run(&mock, &profile);
                AuthRefusal::ExtraUsageNotExcluded
            }
            "not a plan login" => {
                rotate_like_another_run(&mock, &profile);
                let mut credentials = profile.credentials();
                credentials["claudeAiOauth"]["subscriptionType"] = json!("api");
                std::fs::write(
                    profile.dir.join(".credentials.json"),
                    credentials.to_string(),
                )
                .unwrap();
                AuthRefusal::NotPlanLogin(AuthKind::UnknownPlan)
            }
            "nothing shown" => {
                mock.oauth_withhold_profile();
                rotate_like_another_run(&mock, &profile);
                AuthRefusal::AccountNotProven
            }
            _ => AuthRefusal::CredentialGenerationChanged,
        };
        let first = if case == "changed again while checked" {
            mock.oauth_hold_profile();
            rotate_like_another_run(&mock, &profile);
            let (first, ()) = tokio::join!(run.session().send_turn("t2", "again"), async {
                mock.wait_profile_received(2).await;
                rotate_like_another_run(&mock, &profile);
                mock.oauth_release_profile();
            });
            first
        } else {
            run.session().send_turn("t2", "again").await
        };
        assert_refused(&first, expected, case);
        let second = run.session().send_turn("t3", "once more").await;
        assert_refused(&second, AuthRefusal::CredentialGenerationChanged, case);
        assert_eq!(run.input_bytes(), before, "{case}: nothing was written");
        assert_eq!(mock.requests().len(), 1, "{case}: no Messages request");
        assert_nothing_left(&mut run).await;

        // The session that was already running goes on: it is handed another turn after the
        // refusal and answers it.
        let frames = run_turn(session_of(&mut unrelated), "u2", "still there").await;
        assert!(
            reply_of(&frames).starts_with("Mock reply"),
            "{case}: the unrelated session still answers"
        );

        if case == "another account" {
            let other_mock = Mock::start().await;
            let other_root = private_dir();
            let other = Profile::create(other_root.path(), "max", false);
            other.serve(&other_mock);
            let mut unrelated = launch(&other_mock, &other, other.account()).await;
            let frames = run_turn(session_of(&mut unrelated), "u1", "hello").await;
            assert!(reply_of(&frames).starts_with("Mock reply"));
        }
    }
}

// Given: a live session whose credential another run rotated to another account's, a service
//        that holds the check's profile lookup, and a process of the check that is outside the
//        process group the guard kills (it ends only when the test lets it go)
// When: the service is released, so that the check is refused
// Then: the refusal does not come back, and the check's area is not removed, while that process
//       still runs (the tree is retired first, and the area is removed only after it is gone);
//       once the process is let go, the input is the plain account refusal and nothing is left
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_check_is_retired_before_its_area_is_removed() {
    // The race this guards is real and below a millisecond: the processes of the check's
    // namespace are outside the group the guard kills, and stop a moment after it. A test cannot
    // hold that moment open, so a member of the tree that survives the group kill the same way
    // (see `Lingering`) stands for them, and the test, not a clock, lets it go.
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let aux = private_dir();
    let dir = private_dir();
    let area = dir.path().join("session").join("v");
    let lingering = Lingering::new(aux.path(), &area.join("config"));
    let session_id = uuid::Uuid::new_v4().to_string();
    let mut run = Watched {
        launched: Spec::new(&mock, &profile, profile.account())
            .bundle(stand_in_bundle(stub.path(), Entry::Tee, Cli::PassThrough))
            .bwrap(lingering.bwrap())
            .in_dir(dir)
            .session_id(&session_id)
            .launch()
            .await,
        session_id,
    };
    run_turn(run.session(), "t1", "hello").await;
    let before = run.input_bytes();
    let others = Profile {
        account_uuid: unique("another-account-uuid"),
        ..profile.clone()
    };
    mock.oauth_profile(others.service_profile(json!(false)));
    rotate_like_another_run(&mock, &profile);
    mock.oauth_hold_profile();
    let ledger = run.launched.ledger.clone();
    let mut children = ledger.watch_children();
    let mut send = Box::pin(run.session().send_turn("t2", "again"));
    tokio::select! {
        biased;
        sent = &mut send => panic!("the check ended before its lookup: {sent:?}"),
        () = mock.wait_profile_received(2) => {}
    }
    // The check's Claude Code asked the service, so its launch is past the wrapper, which
    // recorded the helper before it ran bwrap. The service holds the lookup, so nothing has
    // been decided yet while what the helper recorded is checked.
    let helper = lingering.report();
    assert_eq!(
        helper.sid, helper.pid,
        "the helper made a session of its own"
    );
    assert_eq!(
        helper.ppid, helper.wrapper,
        "the helper is a child of the launch's root"
    );
    let leaders: Vec<_> = ledger.children().iter().map(|child| child.leader).collect();
    assert!(
        leaders.contains(&Some(i32::try_from(helper.wrapper).unwrap())),
        "the root of the tree is the check's launch: {leaders:?}"
    );
    assert!(lingering.runs(&helper), "the helper runs");
    mock.oauth_release_profile();
    tokio::select! {
        biased;
        sent = &mut send => panic!(
            "the refusal came back while a process of the check still ran: {sent:?}"
        ),
        seen = children.wait_for(|activity| activity.live == 1) => drop(seen.unwrap()),
    }
    assert!(
        lingering.runs(&helper),
        "the helper survived the group kill (the premise of this test)"
    );
    assert!(
        area.join("config").is_dir(),
        "the area was removed while a process of the check still ran"
    );
    lingering.release();
    let refused = send.await;
    assert_refused(&refused, AuthRefusal::AccountMismatch, "another account");
    assert!(!area.exists(), "the area is removed once the tree is gone");
    assert_eq!(run.input_bytes(), before, "nothing was written");
    assert_eq!(mock.requests().len(), 1, "no Messages request");
    assert_nothing_left(&mut run).await;
}

// Given: a live session whose credential another run rotated to another account's, and a check
//        whose area cannot be removed once the check is gone (a plain file took its place)
// When: the input is handed over
// Then: the refusal is the account refusal and it says which area was left; the later input is
//       the refusal of a stopped session; nothing was written; the check's tree is confirmed gone
#[tokio::test(flavor = "multi_thread")]
async fn a_check_area_that_cannot_be_removed_is_reported_with_the_refusal() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    run_turn(run.session(), "t1", "hello").await;
    let before = run.input_bytes();
    let others = Profile {
        account_uuid: unique("another-account-uuid"),
        ..profile.clone()
    };
    mock.oauth_profile(others.service_profile(json!(false)));
    mock.oauth_hold_profile();
    rotate_like_another_run(&mock, &profile);
    let area = run_root(&run.launched).join("v");
    let held = run_root(&run.launched).join("v.held");
    let ledger = run.launched.ledger.clone();
    let mut send = Box::pin(run.session().send_turn("t2", "again"));
    tokio::select! {
        biased;
        sent = &mut send => panic!("the check ended before its lookup: {sent:?}"),
        () = mock.wait_profile_received(2) => {}
    }
    let stuck = area.join("stuck");
    if cfg!(target_os = "macos") {
        // Seatbelt grants the area by its path, so moving it would break the running check: a
        // directory inside it that nobody may change stops the removal instead.
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("kept"), b"in the way").unwrap();
        private(&stuck, 0o500);
    } else {
        // Moved from outside the namespace: what the check's processes have mounted is the
        // directory itself, which stays where it is. A plain file takes its place, so that the
        // removal of the area is refused (not a directory), whoever the user is.
        std::fs::rename(&area, &held).unwrap();
        std::fs::write(&area, b"in the way").unwrap();
    }
    mock.oauth_release_profile();
    let refused = send.await;
    let text = match &refused {
        Err(error) => error.to_string(),
        Ok(()) => panic!("the input was handed over"),
    };
    let expected = BridgeError::Auth(AuthRefusal::AccountMismatch).to_string();
    assert!(
        text.starts_with(&expected),
        "the refusal is the account refusal first: {text}"
    );
    assert!(
        text.contains(&area.display().to_string()),
        "the area that was left is named: {text}"
    );
    let second = run.session().send_turn("t3", "once more").await;
    assert_refused(&second, AuthRefusal::CredentialGenerationChanged, "stopped");
    assert_eq!(run.input_bytes(), before, "nothing was written");
    assert_eq!(mock.requests().len(), 1, "no Messages request");
    let stats = ledger.child_stats();
    assert_eq!(
        (stats.unconfirmed, stats.registered == stats.reaped),
        (0, true),
        "the check's tree is confirmed gone"
    );
    if cfg!(target_os = "macos") {
        private(&stuck, 0o700);
        std::fs::remove_dir_all(&area).unwrap();
    } else {
        std::fs::remove_file(&area).unwrap();
        std::fs::remove_dir_all(&held).unwrap();
    }
    assert_nothing_left(&mut run).await;
}

// Given: a live session whose credential another run rotated, and a service that holds the
//        check's profile lookup
// When: the hand-over is cancelled while the check waits, the service is released, and the input
//       is handed over again
// Then: the cancelled hand-over wrote nothing; the session is not stopped by it; the second
//       hand-over checks again (a lookup of its own) and the input is written once
#[tokio::test(flavor = "multi_thread")]
async fn a_hand_over_cancelled_during_the_check_writes_nothing_and_checks_again_when_repeated() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    run_turn(run.session(), "t1", "hello").await;
    let before = run.input_bytes();
    let new = rotate_like_another_run(&mock, &profile);
    mock.oauth_hold_profile();
    let ledger = run.launched.ledger.clone();
    let alive = || {
        let stats = ledger.child_stats();
        stats.registered - stats.reaped
    };
    {
        // The hand-over is polled by reference, so that it is still alive (and the check with
        // it) when the ledger is looked at, and dropped only afterwards.
        let mut send = Box::pin(run.session().send_turn("t2", "again"));
        tokio::select! {
            sent = &mut send => panic!("the hand-over finished while the check was held: {sent:?}"),
            () = mock.wait_profile_received(2) => {}
        }
        assert_eq!(alive(), 2, "the session and the check are both running");
        drop(send);
    }
    // The check's process is confirmed gone before the hand-over is made again; waiting for the
    // ledger to say so is not a time limit (the runner's watchdog bounds a hang).
    while alive() > 1 {
        tokio::task::yield_now().await;
    }
    assert_eq!(alive(), 1, "only the session is left");
    assert_eq!(ledger.child_stats().unconfirmed, 0);
    assert_eq!(
        run.input_bytes(),
        before,
        "the cancelled hand-over wrote nothing"
    );
    assert_eq!(mock.requests().len(), 1);
    mock.oauth_release_profile();
    let frames = run_turn(run.session(), "t2", "again").await;
    assert!(reply_of(&frames).starts_with("Mock reply"), "{frames:#?}");
    assert_eq!(
        mock.profile_bearers().len(),
        3,
        "the repeated hand-over checked again"
    );
    assert_eq!(mock.bearers().last(), Some(&Some(new)));
    assert_eq!(input_streams(&run), 2);
    assert_nothing_left(&mut run).await;
}

// Given: a live launch that stops on a refresh (the launch of the stage-2 measurement), and the
//        credential then rotated
// When: the next input is handed over
// Then: it is the typed generation refusal, with no further lookup and nothing written
#[tokio::test(flavor = "multi_thread")]
async fn a_launch_that_stops_on_a_refresh_does_not_check_a_changed_credential_again() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let bundle = stand_in_bundle(stub.path(), Entry::Tee, Cli::PassThrough);
    let mut run = Watched {
        launched: Spec::new(&mock, &profile, profile.account())
            .bundle(bundle)
            .stopping_on_refresh()
            .launch()
            .await,
        session_id: String::new(),
    };
    run_turn(run.session(), "t1", "hello").await;
    let before = run.input_bytes();
    rotate_like_another_run(&mock, &profile);
    let refused = run.session().send_turn("t2", "again").await;
    assert_refused(
        &refused,
        AuthRefusal::CredentialGenerationChanged,
        "measurement",
    );
    assert_eq!(run.input_bytes(), before);
    assert_eq!(mock.profile_bearers().len(), 1, "no check was made");
    assert_eq!(mock.requests().len(), 1);
}

// Given: a live session whose credential another run rotated, and the profile's path then
//        pointing at another directory (with a usable credential of the same account) while the
//        directory the session holds was moved away
// When: the next input is handed over
// Then: the check is made over the directory the session holds, not over what the path names
//       now: the launch is the typed `StoreChanged` refusal, Claude Code of the check never
//       started (no further profile lookup), nothing was written, and nothing is left
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_credential_is_checked_over_the_store_the_session_holds() {
    let mock = Mock::start().await;
    let root = private_dir();
    let profile = Profile::create(root.path(), "max", false);
    profile.serve(&mock);
    let stub = private_dir();
    let mut run = watched(&mock, &profile, stub.path()).await;
    run_turn(run.session(), "t1", "hello").await;
    let before = run.input_bytes();
    rotate_like_another_run(&mock, &profile);
    let decoy = decoy_store(root.path(), &profile);
    std::fs::rename(&profile.dir, root.path().join("profile.moved")).unwrap();
    std::fs::rename(&decoy, &profile.dir).unwrap();
    let refused = run.session().send_turn("t2", "again").await;
    assert_refused(&refused, AuthRefusal::StoreChanged, "swapped store");
    assert_eq!(run.input_bytes(), before);
    assert_eq!(mock.profile_bearers().len(), 1, "no lookup over the decoy");
    assert_eq!(mock.requests().len(), 1);
    assert_nothing_left(&mut run).await;
}

/// The record format this build reads (`BINDING_FORMAT` of the SDK's store).
const RECORD_FORMAT: u32 = 2;

/// Writes the SDK session record found in `run`'s directory, claiming to be `owner`'s and in
/// `format`.
fn write_record(run: &str, owner: &str, profile: &str, format: u32) {
    let dir = providers::provider::claude_agent_sdk::run_copy_dir(run).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let record = json!({
        "format": format, "run_id": owner, "profile": profile, "account": "account",
        "session_id": "session",
        "versions": {"protocol": 1, "sdk": "sdk", "claude_code": "cli", "node": "node"},
        "model": live_rig::MODEL, "system_digest": "s", "catalog_digest": "c",
        "max_output_tokens": null, "effort": null,
        "host": {"messages": 0, "fingerprint": "f"}, "sdk": null,
        "pending": [], "turns": 0, "holder": 0,
    });
    std::fs::write(dir.join("binding.json"), record.to_string()).unwrap();
}

// Given: four runs that each send a history (user, assistant, user): one with no session record
//        (as a run that never began on the SDK has none), and three whose record is of an older
//        format, of a newer format, or owned by another run
// When: each sends on the product client, and then a new run with no history sends on it
// Then: each of the four is refused on its own with a reason, with nothing sent to the service
//       and no process launched, and the new run is answered
#[tokio::test(flavor = "multi_thread")]
async fn a_run_with_history_and_no_usable_session_record_is_refused_and_the_next_run_is_served() {
    let rig = live_rig::LiveRig::new().await;
    let profile = rig.settings.profile.clone();
    write_record(
        "run-old-format",
        "run-old-format",
        &profile,
        RECORD_FORMAT - 1,
    );
    write_record(
        "run-new-format",
        "run-new-format",
        &profile,
        RECORD_FORMAT + 1,
    );
    write_record(
        "run-other-owner",
        "run-someone-else",
        &profile,
        RECORD_FORMAT,
    );
    let user = |text: &str| live_rig::LiveRig::text(providers::Role::User, text);
    let history = [
        user("one"),
        live_rig::LiveRig::text(providers::Role::Assistant, "answer"),
        user("two"),
    ];
    let sent_before = rig.mock.requests().len();
    let launched_before = rig.ledger.child_stats().registered;
    for run in [
        "run-missing",
        "run-old-format",
        "run-new-format",
        "run-other-owner",
    ] {
        let refused = rig
            .send(run, &history)
            .await
            .expect_err("a history without a usable record is refused");
        let reason = refused.to_string();
        assert!(!reason.trim().is_empty(), "{run}");
        if run == "run-missing" {
            assert!(
                reason.contains("no Claude Agent SDK session record"),
                "{run}: {reason}"
            );
        }
        assert_eq!(
            rig.mock.requests().len(),
            sent_before,
            "{run}: nothing sent"
        );
        assert_eq!(
            rig.ledger.child_stats().registered,
            launched_before,
            "{run}: nothing launched"
        );
    }
    let fresh = rig
        .send("run-fresh", &[user("hello")])
        .await
        .expect("a run with no history is served");
    assert!(reply_text(&fresh).starts_with("Mock reply"), "{fresh:?}");
    assert_eq!(rig.mock.requests().len(), sent_before + 1);
}

/// The record of the run's last launch (`launch.json`) as the product client keeps it, and the
/// judgement built on it, against the live launch and the credential check of a changed
/// credential.
///
/// Linux only, like the live-rig suites around it: the tests read the recorded tree in `/proc`
/// and count the starts of Claude Code from the Linux helpers (L6: the macOS judgement is covered
/// by the unit tests of `stop`).
#[cfg(target_os = "linux")]
mod stop_evidence {
    use providers::{
        SummaryBoundaryHost,
        provider::claude_agent_sdk as sdk,
        sdk_boundary::{BoundaryFact, Finding, RestartFact, SdkBoundary},
    };

    use super::*;

    fn user(text: &str) -> providers::Message {
        live_rig::LiveRig::text(providers::Role::User, text)
    }

    fn launch_bytes(run: &str) -> Option<Vec<u8>> {
        std::fs::read(sdk::run_copy_dir(run).unwrap().join("launch.json")).ok()
    }

    fn launch_json(run: &str) -> Value {
        serde_json::from_slice(&launch_bytes(run).expect("a launch record")).unwrap()
    }

    fn judged(run: &str) -> Result<(), sdk::StopCause> {
        sdk::confirm_stopped(run)
            .map(|_| ())
            .map_err(|refusal| refusal.cause())
    }

    /// Waits until every process of a recorded tree (`{pid, start}` pairs, as the record keeps
    /// them) is gone or a zombie.
    ///
    /// The one place these tests poll (test-policy's documented exception): the recorded members
    /// are not children of this process (they are re-parented once their parent dies) and nothing
    /// announces their exit, so a condition on `/proc` is the only thing to wait on. Success is the
    /// condition alone; the bound only fails the test and is never part of what passes it.
    async fn wait_tree_gone(tree: &Value) {
        fn procs(tree: &Value) -> Vec<(u64, u64)> {
            let mut found = Vec::new();
            let mut visit = |value: &Value| {
                if let (Some(pid), Some(start)) = (value["pid"].as_u64(), value["start"].as_u64()) {
                    found.push((pid, start));
                }
            };
            visit(&tree["root"]);
            visit(&tree["init"]);
            tree["members"]
                .as_array()
                .into_iter()
                .flatten()
                .for_each(visit);
            found
        }
        fn running(pid: u64, start: u64) -> bool {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest) else {
                return false;
            };
            let fields: Vec<&str> = rest.split_whitespace().collect();
            fields.first() != Some(&"Z")
                && fields.get(19).and_then(|s| s.parse().ok()) == Some(start)
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let all = procs(tree);
        assert!(!all.is_empty(), "the record names a tree: {tree}");
        while all.iter().any(|(pid, start)| running(*pid, *start)) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the recorded tree is still running: {tree}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// A rig whose first request of `run` was served: its record and the tree it names.
    async fn served_once(
        run: &str,
    ) -> (live_rig::LiveRig, Vec<providers::Message>, Vec<u8>, Value) {
        let rig = live_rig::LiveRig::new().await;
        let first = rig.send(run, &[user("one")]).await.unwrap();
        let record = launch_bytes(run).expect("the launch recorded");
        let tree = launch_json(run)["tree"].clone();
        assert_eq!(launch_json(run)["state"], "recorded");
        assert_eq!(judged(run), Err(sdk::StopCause::StillRunning));
        let conversation = vec![user("one"), first.message, user("two")];
        (rig, conversation, record, tree)
    }

    // Given: a live launch whose credential changes under it at every start (the Claude Code
    //        stand-in replaces the credential file), so that the second attempt fails
    // When: the run is asked, and then again after a restart of the core
    // Then: the request is refused for the changed credential after two starts of Claude Code,
    //       nothing is sent, and the second attempt's retired tree is `recorded`, which is
    //       evidence
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_attempt_refused_for_a_changed_credential_records_its_retired_tree() {
        const RUN: &str = "stop-evidence-p1";
        let stub = private_dir();
        let _ = stand_in_bundle(stub.path(), Entry::Tee, Cli::ReplaceCredential);
        let rig = live_rig::LiveRig::with(live_rig::RigSpec {
            bundle: Some(stub.path().to_owned()),
            ..Default::default()
        })
        .await;
        let refused = rig
            .send(RUN, &[user("hello")])
            .await
            .expect_err("a credential that changes at both starts is refused");
        assert!(
            refused
                .to_string()
                .contains("the credential changed after the account was shown"),
            "{refused}"
        );
        let config = sdk::run_copy_dir(RUN).unwrap().join("config");
        assert_eq!(cli_starts(&config).len(), 2, "both attempts started");
        assert_eq!(rig.mock.requests().len(), 0, "nothing was sent");
        assert_eq!(launch_json(RUN)["state"], "recorded");
        wait_tree_gone(&launch_json(RUN)["tree"]).await;
        assert_eq!(judged(RUN), Ok(()));
        sdk::install_host_services(SpawnLedger::new(), &rig.base).unwrap();
        assert_eq!(judged(RUN), Ok(()), "after a restart");
    }

    fn cold_compaction(run: &str) -> SdkBoundary {
        SdkBoundary::new(
            "boundary-1",
            run,
            vec![
                BoundaryFact::Cold(RestartFact::default()),
                BoundaryFact::Compaction {
                    checkpoint: "ckpt-1".into(),
                },
            ],
        )
        .unwrap()
    }

    // Given: a served and finished run, and a store that the next launch refuses before anything
    //        is spawned: once where it is pinned, once where the attempt begins
    // When: the run is asked; then its transcript copy is lost, the core restarts, and the
    //       restart's summary is staged over the store still refused, and over the repaired one
    // Then: each refused launch spawns and sends nothing and leaves the record as it was; the
    //       restart passes the stop judgement and reaches the same credential check again; with
    //       the store repaired the run starts
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_refused_by_the_store_check_before_spawn_restores_the_record_and_the_restart_reaches_the_check_again()
     {
        type Damage = fn(&Path, bool);
        let cases: [(&str, &str, Damage); 2] = [
            (
                "stop-evidence-t1-pin",
                "readable by others or owned by someone else",
                |store, damaged| private(store, if damaged { 0o755 } else { 0o700 }),
            ),
            (
                "stop-evidence-t1-attempt",
                "holds something besides the credential file",
                |store, damaged| {
                    let foreign = store.join(".claude.json");
                    if damaged {
                        std::fs::write(foreign, "{}").unwrap();
                    } else {
                        std::fs::remove_file(foreign).unwrap();
                    }
                },
            ),
        ];
        for (run, refusal, damage) in cases {
            let (rig, conversation, _, tree) = served_once(run).await;
            sdk::finish_run(run);
            sdk::wait_retired().await;
            wait_tree_gone(&tree).await;
            let record = launch_bytes(run).expect("the finished run's record");
            assert_eq!(launch_json(run)["state"], "recorded", "{run}");
            assert_eq!(judged(run), Ok(()), "{run}");
            let sent = rig.mock.requests().len();

            damage(&rig.profile.dir, true);
            let spawned = rig.ledger.child_stats().registered;
            let refused = rig
                .send(run, &conversation)
                .await
                .expect_err("the store is refused");
            assert!(refused.to_string().contains(refusal), "{run}: {refused}");
            assert_eq!(rig.ledger.child_stats().registered, spawned, "{run}");
            assert_eq!(rig.mock.requests().len(), sent, "{run}");
            assert_eq!(launch_bytes(run), Some(record.clone()), "{run}");
            assert_eq!(judged(run), Ok(()), "{run}");

            std::fs::remove_dir_all(sdk::run_copy_dir(run).unwrap().join("config")).unwrap();
            let ledger = SpawnLedger::new();
            sdk::install_host_services(ledger.clone(), &rig.base).unwrap();
            assert_eq!(judged(run), Ok(()), "{run}: after the restart");
            let request = live_rig::LiveRig::request(run, &[user("a summary stands here")]);
            // The host history of a restart, with the one input the lost session never got.
            let before = conversation.as_slice();
            let boundary = cold_compaction(run);
            let finding = rig
                .client
                .restart_summary_finding(&request, before, &boundary)
                .await
                .unwrap();
            assert_eq!(finding, Some(Finding::CopyMissing), "{run}");
            let refused = rig
                .client
                .stage_summary_boundary(&request, before, &boundary)
                .await
                .map(|_| ())
                .expect_err("the store is still refused")
                .to_string();
            assert!(refused.contains(refusal), "{run}: {refused}");
            assert!(
                !refused.contains(sdk::STOP_UNCONFIRMED_TAG)
                    && !refused.contains("launch_unconfirmed"),
                "{run}: {refused}"
            );
            assert_eq!(sdk::current_refusal(run), None, "{run}");
            assert_eq!(ledger.child_stats().registered, 0, "{run}");
            assert_eq!(rig.mock.requests().len(), sent, "{run}");
            assert_eq!(launch_bytes(run), Some(record), "{run}");

            damage(&rig.profile.dir, false);
            let candidate = rig
                .client
                .stage_summary_boundary(&request, before, &boundary)
                .await
                .unwrap_or_else(|error| panic!("{run}: the repaired store starts: {error}"));
            assert!(ledger.child_stats().registered > 0, "{run}");
            assert_eq!(rig.mock.requests().len(), sent, "{run}");
            drop(candidate);
            sdk::release_run(run);
            sdk::wait_retired().await;
        }
    }

    // Given: a launch refused for its account after `ready` (the run is bound to another one)
    // When: the run is asked
    // Then: nothing is sent, and the tree retired for the refusal is `recorded`, which is evidence
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_refused_for_its_account_after_ready_records_its_retired_tree() {
        const RUN: &str = "stop-evidence-t4";
        let rig = live_rig::LiveRig::with(live_rig::RigSpec {
            expected: Some(AccountId::of_uuids("somebody", "else")),
            ..Default::default()
        })
        .await;
        rig.send(RUN, &[user("hello")])
            .await
            .expect_err("another account is refused");
        assert_eq!(rig.mock.requests().len(), 0, "nothing was sent");
        assert_eq!(launch_json(RUN)["state"], "recorded");
        wait_tree_gone(&launch_json(RUN)["tree"]).await;
        assert_eq!(judged(RUN), Ok(()));
    }

    // Given: a live launch whose bridge dies right after it started (the handshake fails)
    // When: the run is asked
    // Then: the request is refused and the record says `launching`
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_that_fails_its_handshake_leaves_the_launch_marker() {
        const RUN: &str = "stop-evidence-p2";
        let stub = private_dir();
        let _ = stand_in_bundle(
            stub.path(),
            Entry::NoisyAndGone("a stand-in that goes"),
            Cli::PassThrough,
        );
        let rig = live_rig::LiveRig::with(live_rig::RigSpec {
            bundle: Some(stub.path().to_owned()),
            ..Default::default()
        })
        .await;
        rig.send(RUN, &[user("hello")])
            .await
            .expect_err("a bridge that goes at once is refused");
        assert_eq!(launch_json(RUN)["state"], "launching");
        assert_eq!(judged(RUN), Err(sdk::StopCause::LaunchUnconfirmed));
    }

    // Given: a served run whose credential is rotated, and the service holding the lookup of the
    //        credential check, so that the check's tree is alive
    // When: the check is held, and then let go
    // Then: while it is held the record is the check's own marker (`launching`, another ID);
    //       afterwards it is the run's own record again (the same ID and the same tree), and the
    //       session is `still_running`
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_that_passes_writes_the_runs_own_record_back() {
        const RUN: &str = "stop-evidence-p3";
        let (rig, conversation, before, _) = served_once(RUN).await;
        rotate_like_another_run(&rig.mock, &rig.profile);
        rig.mock.oauth_hold_profile();
        let served = rig.send(RUN, &conversation);
        let while_held = async {
            rig.mock.wait_profile_received(2).await;
            let marker = launch_json(RUN);
            assert_eq!(marker["state"], "launching");
            assert_ne!(marker["launch"], launch_json_of(&before)["launch"]);
            assert_eq!(judged(RUN), Err(sdk::StopCause::LaunchUnconfirmed));
            rig.mock.oauth_release_profile();
        };
        let (served, ()) = tokio::join!(served, while_held);
        served.expect("the rotated credential is accepted");
        assert_eq!(launch_bytes(RUN).as_deref(), Some(before.as_slice()));
        assert_eq!(judged(RUN), Err(sdk::StopCause::StillRunning));
    }

    fn launch_json_of(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    // Given: a served run whose credential check is held with its tree alive
    // When: the request is cancelled there
    // Then: nothing is written back: the record keeps the check's marker, and it is not evidence
    //       even after the session's tree is gone
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cancelled_check_writes_nothing_back() {
        const RUN: &str = "stop-evidence-p4";
        let (rig, conversation, before, tree) = served_once(RUN).await;
        rotate_like_another_run(&rig.mock, &rig.profile);
        rig.mock.oauth_hold_profile();
        tokio::select! {
            sent = rig.send(RUN, &conversation) => panic!("the check ended before its lookup: {sent:?}"),
            () = rig.mock.wait_profile_received(2) => {}
        }
        rig.mock.oauth_release_profile();
        sdk::wait_retired().await;
        wait_tree_gone(&tree).await;
        let after = launch_json(RUN);
        assert_eq!(after["state"], "launching");
        assert_ne!(after["launch"], launch_json_of(&before)["launch"]);
        assert_eq!(judged(RUN), Err(sdk::StopCause::LaunchUnconfirmed));
    }

    // Given: a served run whose credential is rotated, and a store that the check refuses before
    //        it spawns anything
    // When: the next input is handed over
    // Then: no check process is started and nothing is looked up or sent; the session's own
    //       record is there again, and it is evidence once the session's tree is gone
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_refused_by_the_store_before_its_spawn_writes_the_session_back() {
        const RUN: &str = "stop-evidence-t3a";
        let (rig, conversation, before, tree) = served_once(RUN).await;
        rotate_like_another_run(&rig.mock, &rig.profile);
        std::fs::write(rig.profile.dir.join(".claude.json"), "{}").unwrap();
        let spawned = rig.ledger.child_stats().registered;
        let lookups = rig.mock.profile_bearers().len();
        let sent = rig.mock.requests().len();
        let refused = rig
            .send(RUN, &conversation)
            .await
            .expect_err("a store with a foreign file is refused");
        assert!(
            refused
                .to_string()
                .contains("holds something besides the credential file"),
            "{refused}"
        );
        assert_eq!(rig.ledger.child_stats().registered, spawned, "no check");
        assert_eq!(rig.mock.profile_bearers().len(), lookups, "no lookup");
        assert_eq!(rig.mock.requests().len(), sent);
        assert_eq!(launch_bytes(RUN).as_deref(), Some(before.as_slice()));
        sdk::wait_retired().await;
        wait_tree_gone(&tree).await;
        assert_eq!(judged(RUN), Ok(()));
    }

    // Given: a served run whose credential is rotated, and the profile's path then naming another
    //        directory, so that the check's bridge reports a fatal error in place of `ready`
    // When: the next input is handed over
    // Then: the check was spawned and its tree retired, and still nothing is written back: a
    //       failure before `ready` proves nothing, so the record keeps the check's marker
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_refused_before_ready_writes_nothing_back_even_when_retired() {
        const RUN: &str = "stop-evidence-t5";
        let (rig, conversation, before, tree) = served_once(RUN).await;
        rotate_like_another_run(&rig.mock, &rig.profile);
        let elsewhere = private_dir();
        let decoy = decoy_store(elsewhere.path(), &rig.profile);
        std::fs::rename(&rig.profile.dir, elsewhere.path().join("profile.moved")).unwrap();
        std::fs::rename(&decoy, &rig.profile.dir).unwrap();
        let spawned = rig.ledger.child_stats().registered;
        let lookups = rig.mock.profile_bearers().len();
        let sent = rig.mock.requests().len();
        let refused = rig
            .send(RUN, &conversation)
            .await
            .expect_err("a swapped store is refused")
            .to_string();
        assert!(
            refused.contains(&AuthRefusal::StoreChanged.to_string()),
            "{refused}"
        );
        assert!(!refused.contains("was not confirmed gone"), "{refused}");
        assert!(
            rig.ledger.child_stats().registered > spawned,
            "the check was started"
        );
        assert_eq!(rig.mock.profile_bearers().len(), lookups, "no lookup");
        assert_eq!(rig.mock.requests().len(), sent);
        let after = launch_json(RUN);
        assert_eq!(after["state"], "launching");
        assert_ne!(after["launch"], launch_json_of(&before)["launch"]);
        sdk::wait_retired().await;
        wait_tree_gone(&tree).await;
        assert_eq!(judged(RUN), Err(sdk::StopCause::LaunchUnconfirmed));
    }

    // Given: a served run whose credential is rotated, and a check whose own start sees the
    //        credential change again (the service holds the lookup, and the file is rotated once
    //        more while it waits)
    // When: the check is let go
    // Then: the check is refused for the second change; the tree retired for that refusal is
    //       confirmed gone, so the session's own record is written back byte for byte, and it is
    //       evidence once the session's tree is gone
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_whose_credential_changes_while_it_starts_writes_the_session_back() {
        const RUN: &str = "stop-evidence-p3b-minus";
        let (rig, conversation, before, tree) = served_once(RUN).await;
        rotate_like_another_run(&rig.mock, &rig.profile);
        rig.mock.oauth_hold_profile();
        let served = rig.send(RUN, &conversation);
        let while_held = async {
            rig.mock.wait_profile_received(2).await;
            assert_eq!(launch_json(RUN)["state"], "launching");
            rotate_like_another_run(&rig.mock, &rig.profile);
            rig.mock.oauth_release_profile();
        };
        let (served, ()) = tokio::join!(served, while_held);
        let refused = served.expect_err("a credential that changes while it is checked is refused");
        assert!(
            refused.to_string().contains("credential changed"),
            "{refused}"
        );
        assert_eq!(launch_bytes(RUN).as_deref(), Some(before.as_slice()));
        sdk::wait_retired().await;
        wait_tree_gone(&tree).await;
        assert_eq!(judged(RUN), Ok(()));
    }

    // Given: a served run whose credential is rotated, and a check held right after its marker
    //        (before its tree starts)
    // When: the credential is rotated once more, and the check is let go
    // Then: the check's own start sees the newest credential, passes and ends with its tree
    //       retired, but the credential it proved is not the one that made it necessary: the
    //       request is refused, and the run's own record is written back byte for byte (the
    //       check's tree is confirmed gone), and it is evidence once the session's tree is gone
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_refused_for_a_credential_changed_before_it_started_writes_the_session_back() {
        const RUN: &str = "stop-evidence-p3b-plus";
        let (rig, conversation, before, tree) = served_once(RUN).await;
        let hold = sdk::hold_credential_checks_for_tests(true).unwrap();
        rotate_like_another_run(&rig.mock, &rig.profile);
        let served = rig.send(RUN, &conversation);
        let while_held = async {
            hold.reached().await;
            let marker = launch_json(RUN);
            assert_eq!(marker["state"], "launching");
            assert_ne!(marker["launch"], launch_json_of(&before)["launch"]);
            rotate_like_another_run(&rig.mock, &rig.profile);
            hold.release();
        };
        let (served, ()) = tokio::join!(served, while_held);
        sdk::hold_credential_checks_for_tests(false);
        let refused = served.expect_err("the credential that was proven is not the detected one");
        assert!(
            refused.to_string().contains("credential changed"),
            "{refused}"
        );
        assert_eq!(launch_bytes(RUN).as_deref(), Some(before.as_slice()));
        sdk::wait_retired().await;
        wait_tree_gone(&tree).await;
        assert!(judged(RUN).is_ok(), "{:?}", judged(RUN));
    }

    // Given: a run whose first launch could not take its tree whole (`capture_failed`), whose
    //        credential is then rotated
    // When: the check passes
    // Then: the record is `capture_failed` of the same launch again: the check never replaces the
    //       launch's own snapshot with a tree taken later
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_whose_capture_failed_stays_capture_failed_after_a_recheck() {
        const RUN: &str = "stop-evidence-p5";
        let rig = live_rig::LiveRig::new().await;
        sdk::fail_tree_capture_for_tests(RUN);
        let first = rig.send(RUN, &[user("one")]).await.unwrap();
        let before = launch_bytes(RUN).expect("the launch recorded");
        assert_eq!(launch_json_of(&before)["state"], "capture_failed");
        rotate_like_another_run(&rig.mock, &rig.profile);
        rig.mock.oauth_hold_profile();
        let conversation = [user("one"), first.message, user("two")];
        let served = rig.send(RUN, &conversation);
        let while_held = async {
            rig.mock.wait_profile_received(2).await;
            rig.mock.oauth_release_profile();
        };
        let (served, ()) = tokio::join!(served, while_held);
        served.expect("the rotated credential is accepted");
        assert_eq!(launch_bytes(RUN).as_deref(), Some(before.as_slice()));
        assert_eq!(judged(RUN), Err(sdk::StopCause::CaptureFailed));
    }

    // Given: a served run whose credential is rotated, and a check whose launch record can be
    //        neither marked nor removed: once because the record can be neither written nor
    //        removed, and once because it cannot be read and then cannot be removed
    // When: the next input is handed over
    // Then: no check is started (no process, no lookup), the request is refused as an unverifiable
    //       credential and the session is stopped; the record is byte for byte what it was, and it
    //       is evidence once the session's tree is gone
    #[tokio::test(flavor = "multi_thread")]
    async fn a_recheck_whose_launch_record_can_be_neither_marked_nor_removed_spawns_no_check_and_stops_the_session()
     {
        for (name, unreadable) in [("p6a", false), ("p6b", true)] {
            let run = format!("stop-evidence-{name}");
            let (rig, conversation, before, tree) = served_once(&run).await;
            rotate_like_another_run(&rig.mock, &rig.profile);
            let spawned = rig.ledger.child_stats().registered;
            let lookups = rig.mock.profile_bearers().len();
            if unreadable {
                sdk::fail_next_record_read_for_tests(&run);
                sdk::script_launch_record_faults_for_tests(&run, vec![sdk::RecordFault::Io]);
            } else {
                sdk::script_launch_record_faults_for_tests(
                    &run,
                    vec![sdk::RecordFault::Io, sdk::RecordFault::Io],
                );
            }
            let refused = rig
                .send(&run, &conversation)
                .await
                .expect_err("a check with no record to keep is refused");
            assert!(
                refused
                    .to_string()
                    .contains("cannot be checked against the one the account was shown for"),
                "{name}: {refused}"
            );
            assert_eq!(
                rig.ledger.child_stats().registered,
                spawned,
                "{name}: no check"
            );
            assert_eq!(
                rig.mock.profile_bearers().len(),
                lookups,
                "{name}: no lookup"
            );
            assert_eq!(
                launch_bytes(&run).as_deref(),
                Some(before.as_slice()),
                "{name}: the record"
            );
            sdk::wait_retired().await;
            wait_tree_gone(&tree).await;
            assert!(judged(&run).is_ok(), "{name}: {:?}", judged(&run));
            sdk::forget_run(&run);
            sdk::wait_retired().await;
        }
    }

    // Given: a served run whose credential is rotated to another account, and a record that
    //        cannot be read when the check marks it
    // When: the next input is handed over
    // Then: the record is removed for good before the check starts; the check starts, finds
    //       another account and refuses; nothing is written back, so the record is gone and
    //       stays so after the session's tree is gone (it is never evidence)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_that_cannot_read_the_launch_record_removes_it_for_good() {
        const RUN: &str = "stop-evidence-p7";
        let (rig, conversation, _, tree) = served_once(RUN).await;
        let spawned = rig.ledger.child_stats().registered;
        rotate_to_another_organisation(&rig.mock, &rig.profile);
        sdk::fail_next_record_read_for_tests(RUN);
        rig.send(RUN, &conversation)
            .await
            .expect_err("another account is refused");
        assert!(
            rig.ledger.child_stats().registered > spawned,
            "the check was started"
        );
        assert_eq!(
            rig.mock.profile_bearers().len(),
            2,
            "the start and the check"
        );
        assert_eq!(launch_bytes(RUN), None, "removed for good");
        sdk::wait_retired().await;
        wait_tree_gone(&tree).await;
        assert_eq!(judged(RUN), Err(sdk::StopCause::NotRecorded));
    }
}
