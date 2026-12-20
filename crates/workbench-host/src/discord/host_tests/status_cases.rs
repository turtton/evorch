//! The read-only status of a project's Discord binding (issue #1413) against the same rig:
//! the loopback mock, the fake keyring flags, the manual clock and the temporary database.
//! Completion is judged by ticks, barriers and events, never by sleeping.

use futures_util::FutureExt;
use workbench_protocol::ids::ProjectId as WireProject;
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordObservationFailure,
    DiscordProblem, DiscordReplyPause, DiscordReplyState, DiscordUnresolvedReason,
    ProjectDiscordStatus,
};

/// The first source of a binding, flat: these cases bind one parent channel each.
#[derive(Debug)]
struct Flat {
    binding: String,
    intake_thread: String,
    channel_id: String,
    connection: DiscordConnectionState,
    replies: DiscordReplyState,
    sync_incomplete: bool,
}

fn flat(view: DiscordBindingView) -> Flat {
    let source = view
        .sources
        .first()
        .expect("a binding has a source")
        .clone();
    Flat {
        binding: view.binding,
        intake_thread: view.intake_thread,
        channel_id: source.channel_id,
        connection: source.connection,
        replies: source.replies,
        sync_incomplete: source.sync_incomplete,
    }
}

use super::*;

fn p1() -> WireProject {
    WireProject::new("p1").unwrap()
}

fn p2() -> WireProject {
    WireProject::new("p2").unwrap()
}

fn status_of(rig: &Rig, project: &WireProject) -> ProjectDiscordStatus {
    rig.host.refresh_status();
    rig.host.project_status(project)
}

fn view_of(rig: &Rig, project: &WireProject) -> Flat {
    match status_of(rig, project).binding_status {
        DiscordBindingStatus::Binding(view) => flat(*view),
        other => panic!("a binding was expected: {other:?}"),
    }
}

struct Row {
    name: &'static str,
    root: std::path::PathBuf,
    enabled: bool,
    thread: &'static str,
    channel: &'static str,
    account: &'static str,
}

impl Row {
    fn main(rig: &Rig) -> Self {
        Self {
            name: "main",
            root: rig.root(),
            enabled: true,
            thread: THREAD,
            channel: "200",
            account: "discord",
        }
    }
}

fn write_rows(rig: &Rig, rows: &[Row]) {
    let mut text = String::new();
    for row in rows {
        text.push_str(&format!(
            r#"
[discord.bindings.{name}]
enabled = {enabled}
project_root = "{root}"
bot_user_id = "300"
intake_thread = "{thread}"

[discord.bindings.{name}.credential]
type = "keyring"
service = "evorch"
account = "{account}"

[discord.bindings.{name}.guilds.100.channels.{channel}]
content_disclosure_confirmed = true
auto_reply = false
"#,
            name = row.name,
            enabled = row.enabled,
            root = row.root.display(),
            channel = row.channel,
            thread = row.thread,
            account = row.account,
        ));
    }
    std::fs::write(rig.config_dir().join("config.toml"), text).unwrap();
}

/// Register a second project at a new directory; returns its root.
fn add_second_project(rig: &Rig) -> std::path::PathBuf {
    let root = rig.dir.path().join("second");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let store = SidebarStore::new(rig.config_dir().join("sidebar.json"));
    let mut document = store.read_unlocked().unwrap();
    document.sidebar.projects.push(ProjectRecord {
        id: ProjectId::new("p2"),
        name: "second".into(),
        repo_root: root.clone(),
        allowed_directories: vec![],
        trust: Default::default(),
        next_thread_sandbox_review: None,
    });
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    root
}

fn problem_of(view: &Flat) -> (DiscordProblem, bool) {
    match &view.connection {
        DiscordConnectionState::Retrying { reason, .. } => (*reason, false),
        DiscordConnectionState::Unavailable { reason, .. } => (*reason, true),
        other => panic!("a problem was expected: {other:?}"),
    }
}

#[tokio::test]
async fn a_core_without_a_binding_is_not_configured_for_every_project() {
    let rig = Rig::new(false, false).await;
    add_second_project(&rig);
    for project in [p1(), p2()] {
        assert_eq!(
            status_of(&rig, &project).binding_status,
            DiscordBindingStatus::NotConfigured
        );
    }
}

#[tokio::test]
async fn a_binding_is_shown_only_for_the_project_whose_canonical_root_it_names() {
    let rig = Rig::new(false, false).await;
    let second = add_second_project(&rig);
    let stranger = rig.dir.path().join("stranger");
    std::fs::create_dir_all(&stranger).unwrap();
    // Neither a root that does not exist nor one that no project registered belongs to
    // any project, whatever the binding or its intake thread is called.
    write_rows(
        &rig,
        &[
            Row {
                name: "ghost",
                root: "/evorch-no-such-root/project".into(),
                channel: "201",
                account: "ghost",
                thread: THREAD,
                ..Row::main(&rig)
            },
            Row {
                name: "stranger",
                root: stranger,
                channel: "202",
                account: "stranger",
                thread: "thread-stranger",
                ..Row::main(&rig)
            },
        ],
    );
    rig.host.tick().await;
    for project in [p1(), p2()] {
        assert_eq!(
            status_of(&rig, &project).binding_status,
            DiscordBindingStatus::NotConfigured,
            "{project:?}"
        );
    }
    // A spelling that reaches the project's root through a link is the same root.
    let link = rig.dir.path().join("link");
    test_support::files::symlink_dir(rig.root(), &link).unwrap();
    write_rows(
        &rig,
        &[Row {
            root: link,
            ..Row::main(&rig)
        }],
    );
    rig.host.tick().await;
    assert_eq!(view_of(&rig, &p1()).binding, "main");
    assert_eq!(
        status_of(&rig, &p2()).binding_status,
        DiscordBindingStatus::NotConfigured
    );
    drop(second);
}

#[tokio::test]
async fn a_rejected_binding_says_why_and_connects_once_the_owner_fixes_it() {
    let rig = Rig::new(false, false).await;
    write_rows(
        &rig,
        &[Row {
            thread: "ghost-thread",
            ..Row::main(&rig)
        }],
    );
    rig.host.tick().await;
    let view = view_of(&rig, &p1());
    assert_eq!(
        view.connection,
        DiscordConnectionState::Unresolved {
            reason: DiscordUnresolvedReason::ThreadNotFound
        }
    );
    assert_eq!(view.intake_thread, "ghost-thread");
    assert_eq!(*rig.connects.lock().unwrap(), 0, "nothing was connected");
    assert_eq!(rig.requests().await, 0);

    write_rows(&rig, &[Row::main(&rig)]);
    rig.host.tick().await;
    let view = view_of(&rig, &p1());
    assert!(
        matches!(view.connection, DiscordConnectionState::Connected { .. }),
        "{view:?}"
    );
    assert_eq!(view.replies, DiscordReplyState::Approval);
    assert!(!view.sync_incomplete);
    assert_eq!(view.channel_id, "200");
}

#[tokio::test]
async fn a_binding_that_the_ledger_has_not_recorded_is_shown_as_such_and_a_disabled_one_as_disabled()
 {
    let rig = Rig::new(false, false).await;
    write_rows(&rig, &[Row::main(&rig)]);
    // No tick and no save: the host has not recorded this configuration yet.
    assert_eq!(
        view_of(&rig, &p1()).connection,
        DiscordConnectionState::Unresolved {
            reason: DiscordUnresolvedReason::EpochNotRecorded
        }
    );
    write_rows(
        &rig,
        &[Row {
            enabled: false,
            ..Row::main(&rig)
        }],
    );
    assert_eq!(
        view_of(&rig, &p1()).connection,
        DiscordConnectionState::Disabled
    );
}

#[tokio::test]
async fn an_unreadable_configuration_is_never_shown_as_not_configured() {
    let rig = Rig::new(false, false).await;
    std::fs::write(
        rig.config_dir().join("config.toml"),
        "[discord.bindings.x\n",
    )
    .unwrap();
    assert_eq!(
        status_of(&rig, &p1()).binding_status,
        DiscordBindingStatus::Unobserved {
            reason: DiscordObservationFailure::SettingsUnreadable
        }
    );
    // A core without a Discord host says so for any project.
    let area = crate::areas::settings::SettingsArea::default();
    assert_eq!(
        area.project_discord_status(&p1()).binding_status,
        DiscordBindingStatus::Unobserved {
            reason: DiscordObservationFailure::DiscordUnavailable
        }
    );
}

#[tokio::test]
async fn the_reply_mode_follows_auto_reply() {
    for (auto, expected) in [
        (false, DiscordReplyState::Approval),
        (true, DiscordReplyState::Automatic),
    ] {
        let rig = Rig::new(true, auto).await;
        rig.host.tick().await;
        assert_eq!(view_of(&rig, &p1()).replies, expected);
    }
}

#[tokio::test]
async fn every_stop_reason_is_shown_for_its_bot_and_channel_only_and_is_restored_after_a_restart() {
    let rig = Rig::new(true, false).await;
    let second = add_second_project(&rig);
    drop(second);
    rig.host.tick().await;
    let now = rig.time.0.load(Ordering::SeqCst);
    let handle = rig.storage.handle();
    for (stored, shown) in [
        (
            storage::discord_reply::DiscordReplyPause::Unauthorized,
            DiscordReplyPause::Unauthorized,
        ),
        (
            storage::discord_reply::DiscordReplyPause::Forbidden,
            DiscordReplyPause::Forbidden,
        ),
        (
            storage::discord_reply::DiscordReplyPause::Identity,
            DiscordReplyPause::Identity,
        ),
        (
            storage::discord_reply::DiscordReplyPause::OutcomeUnknown,
            DiscordReplyPause::OutcomeUnknown,
        ),
    ] {
        // Another bot in the same channel and the same bot in another channel are others.
        handle
            .pause_discord_replies("999".into(), "200".into(), stored, now)
            .unwrap();
        handle
            .pause_discord_replies("300".into(), "201".into(), stored, now)
            .unwrap();
        assert_eq!(view_of(&rig, &p1()).replies, DiscordReplyState::Approval);
        handle
            .pause_discord_replies("300".into(), "200".into(), stored, now)
            .unwrap();
        let view = view_of(&rig, &p1());
        assert_eq!(view.replies, DiscordReplyState::Paused { reason: shown });
        assert!(
            matches!(view.connection, DiscordConnectionState::Connected { .. }),
            "the connection is its own fact: {view:?}"
        );
        assert_eq!(
            status_of(&rig, &p2()).binding_status,
            DiscordBindingStatus::NotConfigured,
            "another project is not touched"
        );
        handle
            .reenable_discord_replies("300".into(), "200".into())
            .unwrap();
        handle
            .reenable_discord_replies("999".into(), "200".into())
            .unwrap();
        handle
            .reenable_discord_replies("300".into(), "201".into())
            .unwrap();
    }
    handle
        .pause_discord_replies(
            "300".into(),
            "200".into(),
            storage::discord_reply::DiscordReplyPause::Forbidden,
            now,
        )
        .unwrap();
    // A new core over the same files reads the same stop, before it connects to anything.
    let restarted = DiscordHost::open(DiscordHostParts {
        config_dir: rig.config_dir(),
        sidebar: rig.config_dir().join("sidebar.json"),
        runtime: rig.runtime.downgrade(),
        storage: rig.storage.handle(),
        registry: ApprovalRegistry::for_bus(&rig.runtime.event_bus()),
        clock: rig.time.clone(),
        connector: Arc::new(Loopback {
            origin: rig.server.uri(),
            refuse: Arc::new(Mutex::new(true)),
            guard: rig.guard.clone(),
            gone: rig.gone.clone(),
            connects: Arc::default(),
        }),
    })
    .unwrap();
    restarted.refresh_status();
    let DiscordBindingStatus::Binding(view) = restarted.project_status(&p1()).binding_status else {
        panic!("a binding")
    };
    let view = flat(*view);
    assert_eq!(
        view.replies,
        DiscordReplyState::Paused {
            reason: DiscordReplyPause::Forbidden
        }
    );
    // The restarted host shares the ledger file, so its binding resolves; nothing has been
    // observed for the new core yet, and that is said, not guessed.
    assert_eq!(view.connection, DiscordConnectionState::Unknown);
}

#[tokio::test]
async fn a_poll_403_is_a_permission_gap_and_a_sync_gap_but_no_reply_stop() {
    let rig = Rig::new(true, false).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(1)
        .mount(&rig.server)
        .await;
    rig.host.tick().await;
    let view = view_of(&rig, &p1());
    assert_eq!(problem_of(&view), (DiscordProblem::PermissionDenied, true));
    assert!(view.sync_incomplete);
    assert_eq!(
        view.replies,
        DiscordReplyState::Approval,
        "a history problem is not a reply stop"
    );
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM discord_reply_pause"),
        0,
        "nothing was written as a stop"
    );
}

#[tokio::test]
async fn a_reply_403_stops_replies_while_the_connection_stays_connected() {
    let rig = Rig::new(true, true).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    Mock::given(method("POST"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(1)
        .mount(&rig.server)
        .await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    let answer = rig
        .host
        .reply(&caller, ref_of(&read, "1001"), REPLY.into())
        .await;
    assert_eq!(status_of_answer(answer), "paused");
    let view = view_of(&rig, &p1());
    assert_eq!(
        view.replies,
        DiscordReplyState::Paused {
            reason: DiscordReplyPause::Forbidden
        }
    );
    assert!(matches!(
        view.connection,
        DiscordConnectionState::Connected { .. }
    ));
    assert!(!view.sync_incomplete);
}

fn status_of_answer(answer: DiscordToolAnswer) -> String {
    json_of(answer)["status"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_429_is_a_retry_with_a_time_and_never_a_reply_stop() {
    let rig = Rig::new(true, false).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    Mock::given(method("GET"))
        .and(path(format!("{API}/channels/200/messages")))
        .respond_with(
            ResponseTemplate::new(429).set_body_json(json!({"retry_after": 5.0, "global": false})),
        )
        .with_priority(1)
        .mount(&rig.server)
        .await;
    rig.host.tick().await;
    let view = view_of(&rig, &p1());
    let now = rig.time.0.load(Ordering::SeqCst);
    assert_eq!(
        view.connection,
        DiscordConnectionState::Retrying {
            reason: DiscordProblem::RateLimited,
            next_attempt_at_ms: Some(now + 5_000),
        }
    );
    assert_eq!(view.replies, DiscordReplyState::Approval);
    assert!(!view.sync_incomplete);
}

#[tokio::test]
async fn a_lost_keyring_entry_is_shown_and_the_next_connection_clears_it() {
    let rig = Rig::new(true, false).await;
    rig.host.tick().await;
    *rig.gone.lock().unwrap() = true;
    rig.host.tick().await;
    let view = view_of(&rig, &p1());
    assert_eq!(problem_of(&view), (DiscordProblem::CredentialMissing, true));
    assert_eq!(view.replies, DiscordReplyState::Approval);
    *rig.gone.lock().unwrap() = false;
    rig.time.0.fetch_add(61_000, Ordering::SeqCst);
    rig.host.tick().await;
    assert!(matches!(
        view_of(&rig, &p1()).connection,
        DiscordConnectionState::Connected { .. }
    ));
}

#[tokio::test]
async fn a_locked_keyring_is_a_credential_problem_that_is_retried() {
    let rig = Rig::new(true, false).await;
    *rig.refuse.lock().unwrap() = true;
    rig.host.tick().await;
    let view = view_of(&rig, &p1());
    let now = rig.time.0.load(Ordering::SeqCst);
    assert_eq!(
        view.connection,
        DiscordConnectionState::Unavailable {
            reason: DiscordProblem::CredentialLocked,
            next_attempt_at_ms: Some(now + 60_000),
        }
    );
}

#[tokio::test]
async fn a_sync_gap_stands_beside_the_connection_and_clears_when_the_owner_acts() {
    let rig = Rig::new(true, true).await;
    rig.host.tick().await;
    let generation = rig.host.live()[0].resolved.generation.get();
    let handle = rig.storage.handle();
    handle
        .mark_discord_sync_incomplete("200".into(), generation)
        .unwrap();
    let view = view_of(&rig, &p1());
    assert!(view.sync_incomplete);
    assert!(matches!(
        view.connection,
        DiscordConnectionState::Connected { .. }
    ));
    assert_eq!(view.replies, DiscordReplyState::Automatic);

    // A sync mark of another generation is not this connection's.
    handle
        .mark_discord_sync_incomplete("200".into(), generation + 1)
        .unwrap_err();

    // The owner acts in the intake thread: the flag is cleared, and the runtime tells the
    // host to look again. What is shown is read from the state after the clear.
    let signal = rig.host.status_hub().signal();
    let _ = signal.raised().now_or_never();
    assert!(handle.reset_discord_attention(THREAD.into()).unwrap());
    rig.host.attention_changed();
    signal.raised().await;
    assert!(!view_of(&rig, &p1()).sync_incomplete);
}

#[tokio::test]
async fn a_new_generation_forgets_the_reason_of_the_old_one() {
    let rig = Rig::new(true, false).await;
    *rig.refuse.lock().unwrap() = true;
    rig.host.tick().await;
    assert_eq!(
        problem_of(&view_of(&rig, &p1())),
        (DiscordProblem::CredentialLocked, true)
    );
    // Another channel is another connection: the owner's save records it at once.
    write_rows(
        &rig,
        &[Row {
            channel: "201",
            ..Row::main(&rig)
        }],
    );
    rig.host.observe_saved();
    let view = view_of(&rig, &p1());
    assert_eq!(view.connection, DiscordConnectionState::Unknown);
    assert_eq!(view.channel_id, "201");
}

#[tokio::test]
async fn asking_for_the_status_changes_nothing_and_sends_nothing() {
    let rig = Rig::new(true, true).await;
    let ledger = rig.config_dir().join("discord-epochs.json");
    assert!(!ledger.exists());
    let config_before = std::fs::read(rig.config_dir().join("config.toml")).unwrap();
    let counts = |rig: &Rig| {
        [
            "SELECT COUNT(*) FROM discord_reply_attempts",
            "SELECT COUNT(*) FROM discord_notices",
            "SELECT COUNT(*) FROM discord_scan_state",
            "SELECT COUNT(*) FROM discord_reply_pause",
        ]
        .map(|sql| rig.count(sql))
    };
    let before = counts(&rig);
    for _ in 0..3 {
        let _ = rig.host.project_status(&p1());
        rig.host.refresh_status();
    }
    assert_eq!(counts(&rig), before);
    assert_eq!(rig.requests().await, 0);
    assert_eq!(*rig.connects.lock().unwrap(), 0);
    assert!(!ledger.exists(), "no epoch was recorded by looking");
    assert_eq!(
        std::fs::read(rig.config_dir().join("config.toml")).unwrap(),
        config_before
    );
}

#[tokio::test]
async fn only_the_projects_whose_view_changed_are_published_and_revisions_never_go_back() {
    let rig = Rig::new(true, false).await;
    add_second_project(&rig);
    let published: Arc<Mutex<Vec<(String, u64)>>> = Arc::default();
    rig.host.status_hub().set_publisher({
        let published = published.clone();
        Arc::new(move |project, revision| {
            published
                .lock()
                .unwrap()
                .push((project.as_str().to_owned(), revision));
        })
    });
    rig.host.refresh_status();
    let first = std::mem::take(&mut *published.lock().unwrap());
    assert_eq!(first.len(), 2, "every project is announced once: {first:?}");
    rig.host.refresh_status();
    assert!(published.lock().unwrap().is_empty(), "nothing changed");

    rig.host.tick().await;
    rig.host.refresh_status();
    let after_connect = std::mem::take(&mut *published.lock().unwrap());
    assert_eq!(after_connect.len(), 1);
    assert_eq!(after_connect[0].0, "p1");
    let before = first.iter().find(|(p, _)| p == "p1").unwrap().1;
    assert!(after_connect[0].1 > before);
    assert_eq!(rig.host.project_status(&p1()).revision, after_connect[0].1);
}

#[tokio::test]
async fn a_stale_connection_that_is_being_closed_does_not_hold_back_an_approved_reply_or_the_status()
 {
    let rig = Rig::new(true, false).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    rig.channel.0.lock().unwrap().push((1001, "42".into()));
    rig.host.tick().await;
    let caller = rig.caller();
    let read = json_of(rig.host.read(&caller, None, None).await);
    assert_eq!(
        status_of_answer(
            rig.host
                .reply(&caller, ref_of(&read, "1001"), REPLY.into())
                .await
        ),
        "awaiting_confirmation"
    );
    let mut outcomes = rig.host.approved_outcomes("main:100:200").unwrap();
    let mut stopping = rig.host.reply_stopping("main:100:200").unwrap();

    // The mock cannot be asked for its requests while it holds one in flight.
    let requests = rig.requests().await;

    // The owner approves; the reply task is held at its look at the target.
    rig.hold.armed.store(true, Ordering::SeqCst);
    let registry = ApprovalRegistry::for_bus(&rig.runtime.event_bus());
    let snapshot = registry.list_pending(None, 100).pop().expect("one waits");
    registry
        .resolve_verified(
            &snapshot.id,
            snapshot.revision,
            ApprovalDecision::Approve,
            ApprovalProvenance::DESKTOP,
        )
        .unwrap();
    rig.entered.lock().await.recv().await.unwrap();

    // The owner turns the binding off: the next tick closes the connection and waits for the
    // reply task, holding the tick gate.
    rig.write_config(false, false);
    let host = rig.host.clone();
    let tick = tokio::spawn(async move { host.tick().await });
    stopping.wait_for(|stopping| *stopping).await.unwrap();
    let signal = rig.host.status_hub().signal();
    let _ = signal.raised().now_or_never();

    // The reply settles while the tick still waits for it. Telling the status about it must
    // not wait for the tick, its gate or the connection's shutdown.
    rig.release.send(()).unwrap();
    let outcome = outcomes.recv().await.unwrap();
    signal.raised().await;
    tick.await.unwrap();

    assert_eq!(outcome.status, ReplyStatus::Unavailable);
    assert!(rig.posts().await.is_empty());
    assert_eq!(
        rig.requests().await,
        requests + 1,
        "only the look at the target that was held: neither the reply's end nor the status update started a poll"
    );
    assert_eq!(
        view_of(&rig, &p1()).connection,
        DiscordConnectionState::Disabled
    );
}

pub(super) fn restarted_host(rig: &Rig) -> Arc<DiscordHost> {
    DiscordHost::open(DiscordHostParts {
        config_dir: rig.config_dir(),
        sidebar: rig.config_dir().join("sidebar.json"),
        runtime: rig.runtime.downgrade(),
        storage: rig.storage.handle(),
        registry: ApprovalRegistry::for_bus(&rig.runtime.event_bus()),
        clock: rig.time.clone(),
        connector: Arc::new(Loopback {
            origin: rig.server.uri(),
            refuse: Arc::new(Mutex::new(false)),
            guard: rig.guard.clone(),
            gone: rig.gone.clone(),
            connects: Arc::default(),
        }),
    })
    .unwrap()
}

fn view_after_restart(host: &DiscordHost) -> Flat {
    host.refresh_status();
    match host.project_status(&p1()).binding_status {
        DiscordBindingStatus::Binding(view) => flat(*view),
        other => panic!("a binding was expected: {other:?}"),
    }
}

#[tokio::test]
async fn a_bot_that_lost_its_history_permission_shows_an_incomplete_sync_after_a_restart() {
    let rig = Rig::new(true, false).await;
    rig.channel.0.lock().unwrap().push((1000, "5".into()));
    rig.host.tick().await;
    assert!(!view_of(&rig, &p1()).sync_incomplete);

    // The permission is taken away, and the core restarts: the new connection cannot verify, so
    // it never polls and never writes the stored mark.
    mount_guild_access_over(&rig.server, VIEW, 2).await;
    let restarted = restarted_host(&rig);
    restarted.tick().await;
    let view = view_after_restart(&restarted);
    assert_eq!(
        problem_of(&view),
        (DiscordProblem::HistoryPermissionMissing, true)
    );
    assert!(
        view.sync_incomplete,
        "messages may have gone uncollected while the history cannot be read: {view:?}"
    );
    assert_eq!(
        view.replies,
        DiscordReplyState::Approval,
        "a history problem is not a reply stop"
    );
    assert_eq!(rig.count("SELECT COUNT(*) FROM discord_reply_pause"), 0);
    assert_eq!(
        rig.count("SELECT COUNT(*) FROM discord_scan_state WHERE sync_incomplete = 1"),
        0,
        "the stored mark stays the poll's own and is not copied from the observation"
    );

    // The permission comes back: the next attempt verifies, and the claim goes away by itself.
    mount_guild_access_over(&rig.server, VIEW | HISTORY | (1 << 11), 1).await;
    rig.time.0.fetch_add(61_000, Ordering::SeqCst);
    restarted.tick().await;
    let view = view_after_restart(&restarted);
    assert!(matches!(
        view.connection,
        DiscordConnectionState::Connected { .. }
    ));
    assert!(!view.sync_incomplete);
}

/// A thread of the first project with the given chat role (in the sidebar and in the stored row).
fn add_chat(rig: &Rig, thread: &str, role: workspace_state::ThreadChatRole, row_role: &str) {
    let store = SidebarStore::new(rig.config_dir().join("sidebar.json"));
    let mut document = store.read_unlocked().unwrap();
    let mut record = workspace_state::ThreadRecord::new(
        workspace_state::ThreadId::new(thread),
        workspace_state::ProjectId::new("p1"),
        thread,
    );
    record.chat_role = Some(role);
    document.sidebar.threads.push(record);
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
    drop(lock);
    rig.storage
        .handle()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: thread.into(),
            project_id: Some("p1".into()),
            project_root: Some(rig.root().to_string_lossy().into_owned()),
            chat_role: Some(row_role.into()),
            created_at_ns: 3,
            updated_at_ns: 3,
            ..Default::default()
        }])
        .unwrap();
}

// Given: a project with its intake thread, an ordinary conversation, a Worker conversation and an
//        unused thread of the same project
// When: the core is asked what can be handed work, and to judge the threads a save would name
// Then: only the ordinary conversation is offered; the Worker conversation and the intake are
//       refused as a hand-off with a reason; a thread with no history is an intake candidate and a
//       conversation, a missing one and a Worker conversation are not
#[tokio::test]
async fn the_core_judges_the_intake_and_the_hand_off_a_save_names() {
    use crate::discord::StatusSource;
    use workspace_state::ThreadChatRole::{Orchestrator, Worker};
    let rig = Rig::new(false, false).await;
    add_chat(&rig, "thread-chat", Orchestrator, "Orchestrator");
    add_chat(&rig, "thread-worker", Worker, "Worker");
    let root = rig.root();

    assert_eq!(
        rig.host.hand_off_candidates(&root, THREAD),
        ["thread-chat"],
        "the intake and a Worker conversation are not offered"
    );
    assert_eq!(
        rig.host
            .check_threads(&root, None, Some(("thread-chat", THREAD))),
        Ok(())
    );
    for (thread, why) in [
        ("thread-worker", "ordinary conversation"),
        (THREAD, "intake"),
        ("thread-missing", "not found"),
    ] {
        let refused = rig
            .host
            .check_threads(&root, None, Some((thread, THREAD)))
            .expect_err(thread);
        assert!(
            refused.starts_with("that cannot be the conversation to hand off to:")
                && refused.contains(why),
            "{thread}: {refused}"
        );
    }

    assert_eq!(
        rig.host.check_threads(&root, Some("thread-chat"), None),
        Ok(())
    );
    for (thread, why) in [
        ("thread-worker", "ordinary"),
        ("thread-missing", "not found"),
    ] {
        let refused = rig
            .host
            .check_threads(&root, Some(thread), None)
            .expect_err(thread);
        assert!(
            refused.starts_with("that cannot be the intake thread:") && refused.contains(why),
            "{thread}: {refused}"
        );
    }
    let other = add_second_project(&rig);
    assert!(
        rig.host
            .check_threads(&other, Some("thread-chat"), None)
            .is_err(),
        "a thread of another project is not this project's intake"
    );
}

// Given: a bound channel with nothing stopped
// When: the owner asks to lift each kind of stop, and then the channel of no binding
// Then: nothing is lifted (`Ok(false)`) and a channel the project does not hold is refused
#[tokio::test]
async fn lifting_a_stop_that_is_not_there_lifts_nothing() {
    use crate::discord::StatusSource;
    use workbench_protocol::namespaces::settings::DiscordWriteScope::{Deletes, Replies, Roles};
    let rig = Rig::new(true, false).await;
    for scope in [Replies, Deletes, Roles] {
        assert_eq!(
            rig.host.resume_writes(&p1(), "200", scope),
            Ok(false),
            "{scope:?}"
        );
    }
    assert_eq!(rig.host.resume_writes(&p1(), "999", Deletes), Err(()));
}
