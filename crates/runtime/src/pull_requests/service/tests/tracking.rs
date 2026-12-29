//! Polling, backoff, events and the races of a fetch with Unlink and Link.

use event_bus::{
    PullRequestChangedField, PullRequestEvent, PullRequestFetchStatus, PullRequestLinkEnd,
};
use storage::pull_requests::{DiffTotals, NotificationKey, PullRequestState};

use super::*;
use crate::pull_requests::FetchError;

fn changed(event: &PullRequestEvent) -> (&[PullRequestChangedField], &[String], u64) {
    match event {
        PullRequestEvent::Changed {
            fields,
            notifications,
            transition_seq,
            ..
        } => (fields, notifications, *transition_seq),
        other => panic!("expected a change, got {other:?}"),
    }
}

/// Git for building a checkout: no global or system configuration.
fn git(dir: &std::path::Path, arguments: &[&str]) -> String {
    let mut command = std::process::Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            command.env_remove(name);
        }
    }
    let output = command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
        .args(arguments)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {arguments:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

// Given: a tracked thread whose checkout is on the pull request's branch / When: the checkout
// moves to another branch / Then: the old commit is forgotten and the change is published
#[tokio::test(start_paused = true)]
async fn a_checkout_that_can_no_longer_be_named_forgets_the_old_local_head() {
    let world = World::new();
    let mut process = world.process(enabled());
    let checkout = world.dir.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    git(&checkout, &["init", "--quiet", "--initial-branch", "feat"]);
    std::fs::write(checkout.join("file.txt"), "x").unwrap();
    git(&checkout, &["add", "."]);
    git(&checkout, &["commit", "--quiet", "-m", "initial"]);
    git(
        &checkout,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/turtton/evorch.git",
        ],
    );
    process
        .environment
        .set_directories(vec![std::fs::canonicalize(&checkout).unwrap()]);
    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    let seen = process.next().await;
    let head = process.local_head("t1").unwrap().head_sha;
    assert_eq!(head, git(&checkout, &["rev-parse", "HEAD"]));
    assert!(matches!(&seen, PullRequestEvent::Changed { fields, .. }
        if fields.contains(&PullRequestChangedField::LocalHead)));

    git(&checkout, &["checkout", "--quiet", "-b", "elsewhere"]);
    pass(30).await;

    assert!(
        process.local_head("t1").is_none(),
        "the old commit must not stand for it"
    );
    let events = process.quiet_events().await;
    assert!(events.iter().any(|event| matches!(event,
        PullRequestEvent::Changed { fields, .. }
            if fields == &[PullRequestChangedField::LocalHead])));
}

// Given: a fetch under way / When: tracking is switched off, then the answer arrives / Then:
// nothing is stored or published and no git runs for it
#[tokio::test(start_paused = true)]
async fn switching_tracking_off_during_a_fetch_starts_no_git_afterwards() {
    let world = World::new();
    let mut process = world.process(enabled());
    process
        .environment
        .set_directories(vec![world.dir.path().to_path_buf()]);
    let gate = process.source.push_gate(&key(1));
    process.link("t1", 1).await;
    gate.arrived().await;

    process
        .service
        .update_settings(PullRequestsConfig::default())
        .unwrap();
    gate.release_ok(open_running(1));
    let events = process.quiet_events().await;

    assert!(only_changed(&events).is_empty(), "{events:?}");
    assert_eq!(process.environment.directory_requests(), 0);
    let stored = process
        .storage_handle
        .pull_request_snapshot(&key(1))
        .unwrap()
        .and_then(|snapshot| snapshot.facts);
    assert!(stored.is_none());
}

// Given: tracking is switched off while the directories of a checkout are looked up / When: the
// lookup is done / Then: git is not started
#[tokio::test(start_paused = true)]
async fn switching_tracking_off_while_looking_up_directories_starts_no_git() {
    let world = World::new();
    let mut process = world.process(enabled());
    let checkout = world.dir.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    process.environment.set_directories(vec![checkout]);
    let service = process.service.clone();
    process.environment.on_directories(move || {
        service
            .update_settings(PullRequestsConfig::default())
            .unwrap();
    });
    process.source.push_ok(&key(1), open_running(1));

    process.link("t1", 1).await;
    let events = process.quiet_events().await;

    assert_eq!(process.environment.directory_requests(), 1);
    assert_eq!(process.environment.resolutions(), 0);
    assert!(process.local_head("t1").is_none(), "{events:?}");
}

// Given: a pull request waiting for its next poll / When: the settings change at the same time as
// something else wakes the scheduler / Then: the new settings apply whichever wake it reacts to
#[tokio::test(start_paused = true)]
async fn new_settings_apply_to_a_waiting_poll_even_when_another_wake_comes_with_them() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_passing(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    assert_eq!(
        process.source.calls().len(),
        1,
        "the next poll is 300 s away"
    );

    process
        .service
        .update_settings(PullRequestsConfig {
            enabled: true,
            stable_poll_seconds: 60,
            ..PullRequestsConfig::default()
        })
        .unwrap();
    process.service.notify_changed();
    settle().await;

    assert_eq!(
        process.source.calls().len(),
        2,
        "the waiting poll was brought forward"
    );
}

// Given: tracking is switched off while a fetch is being numbered (a wait on the blocking pool
// right before gh) / When: the numbering is done / Then: gh is not started
#[tokio::test(start_paused = true)]
async fn switching_tracking_off_after_the_wait_for_the_fetch_number_starts_no_gh() {
    let world = World::new();
    let process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    let service = process.service.clone();
    process.at_stage(Stage::BeginFetch, move || {
        service
            .update_settings(PullRequestsConfig::default())
            .unwrap();
    });

    process
        .service
        .link("t1", &format!("{REPOSITORY}#1"), 0)
        .await
        .unwrap();
    settle().await;

    assert!(process.source.calls().is_empty(), "gh was started");
}

// Given: tracking is switched off while the look for a checkout waits for the blocking pool /
// When: the work runs / Then: git is not started
#[tokio::test(start_paused = true)]
async fn switching_tracking_off_after_the_wait_for_the_pool_starts_no_git() {
    let world = World::new();
    let process = world.process(enabled());
    let checkout = world.dir.path().join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    process.environment.set_directories(vec![checkout]);
    process.source.push_ok(&key(1), open_running(1));
    let service = process.service.clone();
    process.at_stage(Stage::Checkout, move || {
        service
            .update_settings(PullRequestsConfig::default())
            .unwrap();
    });

    process
        .service
        .link("t1", &format!("{REPOSITORY}#1"), 0)
        .await
        .unwrap();
    settle().await;

    assert_eq!(process.environment.directory_requests(), 1);
    assert_eq!(process.environment.resolutions(), 0, "git was started");
}

// Given: a merged pull request that a refresh cannot fetch / When: time passes / Then: it is still
// left alone (the refresh's failure does not restart the polling), and the next explicit refresh
// that finds it open resumes the polling
#[tokio::test(start_paused = true)]
async fn a_failed_refresh_of_a_merged_pull_request_does_not_restart_the_polling() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(
        &key(1),
        fetched(1, facts(PullRequestState::Merged, passing())),
    );
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    assert_eq!(process.source.calls().len(), 1);

    process
        .source
        .push_err(&key(1), FetchError::Network("down".into()));
    process.service.refresh("t1", None).await.unwrap();
    settle().await;
    assert_eq!(
        process.source.calls().len(),
        2,
        "the refresh fetched and failed"
    );

    pass(1_000_000).await;
    assert_eq!(
        process.source.calls().len(),
        2,
        "a merged pull request stays left alone, whatever the failed refresh's backoff"
    );

    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.service.refresh("t1", None).await.unwrap();
    settle().await;
    assert_eq!(process.source.calls().len(), 3);
    pass(30).await;
    assert_eq!(process.source.calls().len(), 4, "the polling resumed");
}

// Given: a pull request this process tracks as open, whose shared snapshot another process then
// updates to merged / When: this process plans again / Then: it leaves the pull request alone
// (no further fetch), and an explicit refresh that finds it open resumes the polling
#[tokio::test(start_paused = true)]
async fn a_merge_found_in_the_shared_snapshot_stops_the_polling_of_a_tracked_key() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    assert_eq!(process.source.calls().len(), 1);

    // Another process's fetch stores the merge.
    let seq = process
        .storage_handle
        .begin_pull_request_fetch(&key(1))
        .unwrap();
    process
        .storage_handle
        .commit_pull_request_fetch(&key(1), seq, facts(PullRequestState::Merged, passing()), 5)
        .unwrap();
    process.service.notify_changed();
    settle().await;
    pass(3_600).await;
    assert_eq!(
        process.source.calls().len(),
        1,
        "the merge in the shared snapshot is honoured"
    );

    process.service.refresh("t1", None).await.unwrap();
    settle().await;
    assert_eq!(
        process.source.calls().len(),
        2,
        "an explicit refresh fetches"
    );
    pass(30).await;
    assert_eq!(
        process.source.calls().len(),
        3,
        "it found the pull request open: polling resumed"
    );
}

/// The shared snapshot of pull request 1, as another process leaves it after a merge.
fn another_process_stores_a_merge(process: &Process) {
    let seq = process
        .storage_handle
        .begin_pull_request_fetch(&key(1))
        .unwrap();
    process
        .storage_handle
        .commit_pull_request_fetch(&key(1), seq, facts(PullRequestState::Merged, passing()), 5)
        .unwrap();
}

// Given: a plan that read a merge from the shared snapshot, and an old fetch that finishes with a
// failure before the plan is applied / When: the retry deadline passes / Then: the merge was
// still honoured: a failure settles no fact, so it does not make the plan look stale
#[tokio::test(start_paused = true)]
async fn a_failed_fetch_finishing_during_a_plan_does_not_discard_a_merge_it_read() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    another_process_stores_a_merge(&process);
    let inner = Arc::clone(process.service.inner());
    process.at_stage(Stage::Planned, move || {
        let flight = Arc::new(crate::pull_requests::service::Flight::new(Vec::new()));
        inner.finish(
            &key(1),
            &flight,
            crate::pull_requests::service::FlightOutcome::Failed {
                seq: 99,
                error: FetchError::Network("down".into()),
            },
        );
        // The plan stayed stopped long enough for the retry deadline to pass.
        let mut state = inner.lock();
        state.keys.get_mut(&key(1)).unwrap().next_due = Some(tokio::time::Instant::now());
    });

    process.service.notify_changed();
    settle().await;
    pass(1_000_000).await;

    assert_eq!(
        process.source.calls().len(),
        1,
        "the merge stops the polling, whatever the stale failure's retry deadline"
    );
}

// Given: a plan that read a merge, and a newer fetch of this process that found the pull request
// open before the plan is applied / When: the plan is applied / Then: it does not undo the newer
// success: the polling goes on
#[tokio::test(start_paused = true)]
async fn an_older_plan_does_not_undo_a_newer_open_success() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    another_process_stores_a_merge(&process);
    let inner = Arc::clone(process.service.inner());
    let storage = process.storage_handle.clone();
    process.at_stage(Stage::Planned, move || {
        // This process's newer fetch found the pull request open, and stored it.
        let seq = storage.begin_pull_request_fetch(&key(1)).unwrap();
        storage
            .commit_pull_request_fetch(&key(1), seq, facts(PullRequestState::Open, running()), 6)
            .unwrap();
        let flight = Arc::new(crate::pull_requests::service::Flight::new(Vec::new()));
        inner.finish(
            &key(1),
            &flight,
            crate::pull_requests::service::FlightOutcome::Committed {
                seq,
                pending: true,
                terminal: false,
                stored: true,
            },
        );
    });

    process.service.notify_changed();
    settle().await;
    pass(30).await;

    assert_eq!(
        process.source.calls().len(),
        2,
        "the newer open success keeps the polling going"
    );
}

/// Ends a flight of pull request 1 the way a finished fetch of this process would.
fn finish_committed(process: &Process, seq: u64, stored: bool) {
    let flight = Arc::new(crate::pull_requests::service::Flight::new(Vec::new()));
    process.service.inner().finish(
        &key(1),
        &flight,
        crate::pull_requests::service::FlightOutcome::Committed {
            seq,
            pending: true,
            terminal: false,
            stored,
        },
    );
}

// Given: a fetch of this process that found the pull request open and was stored, whose delivery
// is slow, while another owner stored a merge that the scheduler already adopted / When: the
// slow fetch finishes / Then: the older "open" does not undo the merge: nothing is fetched
// again
#[tokio::test(start_paused = true)]
async fn a_stored_fetch_finishing_after_a_newer_merge_was_adopted_does_not_undo_it() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    another_process_stores_a_merge(&process);
    process.service.notify_changed();
    settle().await;

    // The fetch that was stored first (seq 1) ends only now.
    finish_committed(&process, 1, true);
    {
        // Looked at before the scheduler can run again: the finish itself keeps the newer view.
        let state = process.service.inner().lock();
        let entry = state.keys.get(&key(1)).unwrap();
        assert!(entry.terminal, "the entry is still done");
        assert_eq!(entry.adopted_seq, 2, "it still stands on the merge");
        assert_eq!(entry.next_due, None, "and nothing is due");
    }
    pass(1_000_000).await;

    assert_eq!(
        process.source.calls().len(),
        1,
        "the merge of the newer sequence stays adopted"
    );
}

// Given: a fetch that storage refused because a newer success was already stored / When: it
// finishes / Then: its read of the pull request is not taken as a fact: the entry keeps what it
// had adopted, and the next plan reads the stored merge
#[tokio::test(start_paused = true)]
async fn a_fetch_refused_by_storage_is_not_taken_as_the_state() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    another_process_stores_a_merge(&process);

    // A fetch of seq 1 found it open, but storage already holds the merge of seq 2.
    finish_committed(&process, 5, false);
    {
        let state = process.service.inner().lock();
        let entry = state.keys.get(&key(1)).unwrap();
        assert_eq!(entry.adopted_seq, 1, "a refused result adopts nothing");
        assert!(!entry.terminal);
    }
    process.service.notify_changed();
    settle().await;
    pass(1_000_000).await;

    assert_eq!(
        process.source.calls().len(),
        1,
        "the plan adopted the stored merge: the polling stopped"
    );
    let state = process.service.inner().lock();
    assert!(state.keys.get(&key(1)).unwrap().terminal);
}

// Given: tracking is off and a link exists / When: time passes / Then: nothing is fetched,
// decisions are refused, and turning it on starts the fetch
#[tokio::test(start_paused = true)]
async fn a_disabled_service_fetches_nothing_and_refuses_decisions() {
    let world = World::new();
    let mut process = world.process(PullRequestsConfig::default());
    process.source.push_ok(&key(1), open_running(1));

    let refused = process
        .service
        .link("t1", &format!("{REPOSITORY}#1"), 0)
        .await;
    process.link_directly("t1", 1);
    pass(3_600).await;

    assert!(matches!(refused, Err(PullRequestError::Disabled)));
    assert!(process.source.calls().is_empty());
    assert!(process.quiet_events().await.is_empty());
    process.service.update_settings(enabled()).unwrap();
    assert!(matches!(
        process.next().await,
        PullRequestEvent::Changed { .. }
    ));
    assert_eq!(process.source.calls().len(), 1);
}

// Given: a link whose title is edited on GitHub while its facts stay the same / When: the next
// fetch finds it / Then: a display-only change is published, without a notification, and the
// stored title is the new one; a fetch that finds the same title publishes nothing
#[tokio::test(start_paused = true)]
async fn a_title_edit_alone_is_published_for_the_display_without_a_notification() {
    let world = World::new();
    let mut process = world.process(enabled());
    process
        .source
        .push_ok(&key(1), titled(open_passing(1), "First title"));
    process
        .source
        .push_ok(&key(1), titled(open_passing(1), "Second title"));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    let baseline = process.next().await;
    assert_eq!(
        changed(&baseline).0.len(),
        6,
        "the first fetch is a baseline"
    );

    pass(300).await;
    let edited = process.next().await;

    let (fields, notifications, _) = changed(&edited);
    assert_eq!(fields, [PullRequestChangedField::Display]);
    assert!(notifications.is_empty());
    let snapshot = process
        .storage_handle
        .pull_request_snapshot(&key(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.display.title.as_ref().map(|title| title.as_str()),
        Some("Second title")
    );
    pass(300).await;
    assert_eq!(process.source.calls().len(), 3);
    assert!(
        process.quiet_events().await.is_empty(),
        "the same title again publishes nothing"
    );
}

// Given: a link whose description is edited on GitHub while its facts and title stay the same /
// When: the next fetch finds it / Then: a display-only change is published, without a
// notification, and the stored description is the new one; the same text again publishes nothing
#[tokio::test(start_paused = true)]
async fn a_body_edit_alone_is_published_for_the_display_without_a_notification() {
    let world = World::new();
    let mut process = world.process(enabled());
    process
        .source
        .push_ok(&key(1), described(open_passing(1), "first\n\ntext"));
    process
        .source
        .push_ok(&key(1), described(open_passing(1), "second\n\ntext"));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;

    pass(300).await;
    let edited = process.next().await;

    let (fields, notifications, _) = changed(&edited);
    assert_eq!(fields, [PullRequestChangedField::Display]);
    assert!(notifications.is_empty());
    let snapshot = process
        .storage_handle
        .pull_request_snapshot(&key(1))
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.display.body.as_ref().map(|body| body.as_str()),
        Some("second\n\ntext")
    );
    pass(300).await;
    assert!(
        process.quiet_events().await.is_empty(),
        "the same description again publishes nothing"
    );
}

fn stored_totals(process: &Process) -> Option<DiffTotals> {
    process
        .storage_handle
        .pull_request_snapshot(&key(1))
        .unwrap()
        .unwrap()
        .display
        .diff_totals
}

// Given: a link whose diff totals change on GitHub while everything else stays the same / When:
// the next fetch finds it / Then: a display-only change is published, without a notification,
// and the same totals again publish nothing
#[tokio::test(start_paused = true)]
async fn a_change_of_the_diff_totals_alone_is_published_for_the_display() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), sized(open_passing(1), 10));
    process.source.push_ok(&key(1), sized(open_passing(1), 20));
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;

    pass(300).await;
    let edited = process.next().await;

    let (fields, notifications, _) = changed(&edited);
    assert_eq!(fields, [PullRequestChangedField::Display]);
    assert!(notifications.is_empty());
    assert_eq!(
        stored_totals(&process),
        sized(open_passing(1), 20).display.diff_totals
    );
    pass(300).await;
    assert!(
        process.quiet_events().await.is_empty(),
        "the same totals again publish nothing"
    );
}

// Given: a push that changes the head commit and the size of the change / When: the next fetch
// finds it / Then: the new totals are stored with the new head by that one fetch
#[tokio::test(start_paused = true)]
async fn a_push_brings_its_diff_totals_with_the_first_fetch() {
    let world = World::new();
    let mut process = world.process(enabled());
    let mut pushed = sized(open_running(1), 20);
    pushed.facts.head_sha = "b".repeat(40);
    pushed.facts.checks[0].head_sha = "b".repeat(40);
    process.source.push_ok(&key(1), sized(open_running(1), 10));
    process.source.push_ok(&key(1), pushed.clone());
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;

    pass(30).await;
    let after_push = process.next().await;

    let (fields, _, _) = changed(&after_push);
    assert!(fields.contains(&PullRequestChangedField::HeadSha));
    assert!(fields.contains(&PullRequestChangedField::Display));
    assert_eq!(stored_totals(&process), pushed.display.diff_totals);
    assert_eq!(process.source.calls().len(), 2);
}

// Given: stored totals that a foreign writer damaged / When: the next fetch replaces them, with
// or without totals / Then: the repair is published as a display-only change, and only once
#[tokio::test(start_paused = true)]
async fn repairing_unreadable_diff_totals_is_published_for_the_display() {
    for repaired in [open_passing(1), sized(open_passing(1), 10)] {
        let world = World::new();
        let mut process = world.process(enabled());
        process.source.push_ok(&key(1), sized(open_passing(1), 10));
        process.source.push_ok(&key(1), repaired.clone());
        process.source.repeat_last();
        process.link("t1", 1).await;
        process.next().await;
        process.next().await;
        let sql = rusqlite::Connection::open(world.dir.path().join("evorch.db")).unwrap();
        sql.execute("UPDATE pull_request_snapshots SET diff_additions = 'x'", [])
            .unwrap();
        assert_eq!(stored_totals(&process), Some(DiffTotals::Unreadable));

        pass(300).await;
        let fixed = process.next().await;

        let (fields, notifications, _) = changed(&fixed);
        assert_eq!(fields, [PullRequestChangedField::Display]);
        assert!(notifications.is_empty());
        assert_eq!(stored_totals(&process), repaired.display.diff_totals);
        pass(300).await;
        assert!(
            process.quiet_events().await.is_empty(),
            "the same answer again publishes nothing"
        );
    }
}

// Given: a title edit together with a merge / When: fetched / Then: the merge keeps its own
// notification and the display change adds none
#[tokio::test(start_paused = true)]
async fn a_title_edit_with_a_merge_adds_no_notification_of_its_own() {
    let world = World::new();
    let mut process = world.process(enabled());
    process
        .source
        .push_ok(&key(1), titled(open_running(1), "Before"));
    process.source.push_ok(
        &key(1),
        titled(
            fetched(1, facts(PullRequestState::Merged, passing())),
            "After",
        ),
    );
    process.source.repeat_last();
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;

    pass(30).await;
    let merged = process.next().await;

    let (fields, notifications, _) = changed(&merged);
    assert!(fields.contains(&PullRequestChangedField::State));
    assert!(fields.contains(&PullRequestChangedField::Display));
    assert_eq!(notifications, ["merged"]);
}

// Given: tracking is on but no thread is linked / When: time passes / Then: nothing is fetched
#[tokio::test(start_paused = true)]
async fn an_unlinked_service_fetches_nothing() {
    let world = World::new();
    let mut process = world.process(enabled());

    pass(3_600).await;

    assert!(process.source.calls().is_empty());
    assert!(process.quiet_events().await.is_empty());
}

// Given: a link whose checks run, then settle / When: time passes / Then: the fetches come at
// the pending interval, then the stable one, and only a change is published
#[tokio::test(start_paused = true)]
async fn polling_is_quick_while_checks_run_and_slow_once_they_settled() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.push_ok(&key(1), open_passing(1));
    process.source.repeat_last();

    process.link("t1", 1).await;
    let linked = process.next().await;
    let baseline = process.next().await;

    assert!(matches!(linked, PullRequestEvent::Linked { .. }));
    let (fields, notifications, first_seq) = changed(&baseline);
    assert_eq!(fields.len(), 6, "the first fetch is a baseline");
    assert!(notifications.is_empty());
    assert_eq!(process.source.calls().len(), 1);

    pass(29).await;
    assert_eq!(process.source.calls().len(), 1, "pending interval is 30 s");
    pass(1).await;
    assert_eq!(process.source.calls().len(), 2);
    let settled = process.next().await;
    let (fields, notifications, second_seq) = changed(&settled);
    assert_eq!(fields, [PullRequestChangedField::Checks]);
    assert_eq!(notifications, ["checks_passed"]);
    assert_eq!(second_seq, first_seq + 1);

    pass(299).await;
    assert_eq!(process.source.calls().len(), 2, "stable interval is 300 s");
    pass(1).await;
    assert_eq!(process.source.calls().len(), 3);
    assert!(
        process.quiet_events().await.is_empty(),
        "a fetch that finds nothing new publishes nothing"
    );
    process.source.push_ok(
        &key(1),
        fetched(1, facts(PullRequestState::Open, failing())),
    );
    process.source.repeat_last();
    pass(300).await;
    let next = process.next().await;
    assert_eq!(
        changed(&next).2,
        second_seq + 1,
        "no transition number was spent on the quiet fetch"
    );
}

// Given: failures of one class, then another, then a success / When: time passes / Then:
// the waits double, the problem is published when its class changes and when it ends, and
// not on every attempt
#[tokio::test(start_paused = true)]
async fn failures_back_off_and_are_published_only_when_their_class_changes() {
    let world = World::new();
    let mut process = world.process(enabled());
    for _ in 0..3 {
        process
            .source
            .push_err(&key(1), FetchError::Network("down".into()));
    }
    process
        .source
        .push_err(&key(1), FetchError::RateLimited("slow down".into()));
    process.source.push_ok(&key(1), open_running(1));
    process.link("t1", 1).await;
    settle().await;
    assert_eq!(process.source.calls().len(), 1);

    pass(59).await;
    assert_eq!(
        process.source.calls().len(),
        1,
        "the first retry waits 60 s"
    );
    pass(1).await;
    assert_eq!(process.source.calls().len(), 2);
    pass(119).await;
    assert_eq!(process.source.calls().len(), 2, "then 120 s");
    pass(1).await;
    assert_eq!(process.source.calls().len(), 3);
    pass(239).await;
    assert_eq!(process.source.calls().len(), 3, "then 240 s");
    pass(1).await;
    assert_eq!(process.source.calls().len(), 4);
    pass(480).await;
    assert_eq!(process.source.calls().len(), 5);

    let events = process.quiet_events().await;
    let statuses: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            PullRequestEvent::FetchStatusChanged { status, .. } => Some(status.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        vec![
            PullRequestFetchStatus::Failing("network".into()),
            PullRequestFetchStatus::Failing("rate_limited".into()),
            PullRequestFetchStatus::Recovered,
        ]
    );
    assert!(
        matches!(events.last(), Some(PullRequestEvent::Changed { .. })),
        "the facts follow the recovery"
    );
}

// Given: a merged pull request / When: time passes / Then: it is not fetched again until a
// refresh finds it open, and then the polling resumes
#[tokio::test(start_paused = true)]
async fn a_merged_pull_request_stops_until_a_refresh_finds_it_open() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(
        &key(1),
        fetched(1, facts(PullRequestState::Merged, passing())),
    );
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;

    pass(86_400).await;
    assert_eq!(
        process.source.calls().len(),
        1,
        "a merged pull request is left alone"
    );

    process.source.push_ok(&key(1), open_running(1));
    process.source.repeat_last();
    process.service.refresh("t1", None).await.unwrap();
    let reopened = process.next().await;
    let (fields, notifications, _) = changed(&reopened);
    assert!(fields.contains(&PullRequestChangedField::State));
    assert_eq!(notifications, ["reopened"]);
    assert_eq!(process.source.calls().len(), 2);
    pass(30).await;
    assert_eq!(process.source.calls().len(), 3, "polling resumed");
}

// Given: two threads that track one pull request, one fetch held / When: the second links,
// the first unlinks, and the fetch is released / Then: one fetch served both, the unlinked
// thread hears nothing, the other one does, and the facts are stored
#[tokio::test(start_paused = true)]
async fn one_fetch_serves_every_thread_and_an_unlink_does_not_cancel_it() {
    let world = World::new();
    let mut process = world.process(enabled());
    let gate = process.source.push_gate(&key(1));
    process.link("t1", 1).await;
    gate.arrived().await;

    process.link("t2", 1).await;
    let revision = process.state("t1").lifecycle_revision;
    process.service.unlink("t1", revision, None).await.unwrap();
    settle().await;
    assert_eq!(process.source.calls().len(), 1, "single-flight");
    gate.release_ok(open_running(1));

    let events = process.quiet_events().await;
    let t1: Vec<_> = events.iter().filter(|e| e.thread_id() == "t1").collect();
    let t2: Vec<_> = events.iter().filter(|e| e.thread_id() == "t2").collect();
    assert!(
        t1.iter()
            .all(|event| !matches!(event, PullRequestEvent::Changed { .. })),
        "{t1:?}"
    );
    assert!(matches!(
        t1.last(),
        Some(PullRequestEvent::Unlinked {
            reason: PullRequestLinkEnd::Unlinked,
            ..
        })
    ));
    assert!(
        t2.iter()
            .any(|event| matches!(event, PullRequestEvent::Changed { .. })),
        "{t2:?}"
    );
    let snapshot = process
        .storage_handle
        .pull_request_snapshot(&key(1))
        .unwrap()
        .unwrap();
    assert!(snapshot.facts.is_some(), "the shared fetch was kept");
    assert_eq!(process.source.calls().len(), 1);
}

// Given: a fetch held for pull request 1 / When: the thread is linked to pull request 2 as well
// and the old fetch is released / Then: each link gets its own answer, and the first one is
// still delivered to the link it was made for
#[tokio::test(start_paused = true)]
async fn an_answer_is_delivered_to_its_own_link_when_another_is_added() {
    let world = World::new();
    let mut process = world.process(enabled());
    let gate = process.source.push_gate(&key(1));
    process.source.push_ok(&key(2), open_running(2));
    process.link("t1", 1).await;
    gate.arrived().await;
    process.link("t1", 2).await;
    settle().await;

    gate.release_ok(open_running(1));
    let events = process.quiet_events().await;

    let mut numbers: Vec<_> = only_changed(&events)
        .iter()
        .map(|change| (change.pull_request().number, change.link_revision()))
        .collect();
    numbers.sort_unstable();
    assert_eq!(numbers, vec![(1, 1), (2, 2)], "{events:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, PullRequestEvent::Unlinked { .. }))
    );
}

// Given: a fetch held for pull request 1 and a second link to pull request 2 / When: the first
// link is unlinked and the old fetch is released / Then: its answer is not delivered to anyone and
// the other link is not touched
#[tokio::test(start_paused = true)]
async fn an_answer_for_an_unlinked_link_is_not_delivered_and_the_other_link_is_kept() {
    let world = World::new();
    let mut process = world.process(enabled());
    let gate = process.source.push_gate(&key(1));
    process.source.push_ok(&key(2), open_running(2));
    process.link("t1", 1).await;
    gate.arrived().await;
    process.link("t1", 2).await;
    settle().await;
    let revision = process.state("t1").lifecycle_revision;
    process
        .service
        .unlink("t1", revision, Some(1))
        .await
        .unwrap();

    gate.release_ok(open_running(1));
    let events = process.quiet_events().await;

    let changes = only_changed(&events);
    assert_eq!(changes.len(), 1, "{events:?}");
    assert_eq!(changes[0].pull_request().number, 2);
    let state = process.state("t1");
    assert_eq!(
        state
            .active_links
            .iter()
            .map(|link| link.key.number)
            .collect::<Vec<_>>(),
        vec![2]
    );
}

// Given: a decision made from an old window / When: it names an old revision / Then: it is
// refused and the newer link stays
#[tokio::test(start_paused = true)]
async fn a_stale_window_cannot_unlink_a_newer_link() {
    let world = World::new();
    let process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.push_ok(&key(2), open_running(2));
    process.link("t1", 1).await;
    let stale = process.state("t1").lifecycle_revision;
    process.link("t1", 2).await;

    let outcome = process.service.unlink("t1", stale, None).await;

    assert!(matches!(outcome, Err(PullRequestError::StaleRevision)));
    assert_eq!(process.state("t1").primary().cloned().unwrap().key, key(2));
}

// Given: a change that gives reason for a notification / When: it is published / Then: the
// notification key was claimed exactly once and cannot be claimed again
#[tokio::test(start_paused = true)]
async fn a_notification_is_claimed_once_for_its_transition() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.push_ok(
        &key(1),
        fetched(1, facts(PullRequestState::Open, failing())),
    );
    process.link("t1", 1).await;
    process.next().await;
    process.next().await;
    pass(30).await;

    let failure = process.next().await;

    let (_, notifications, seq) = changed(&failure);
    assert_eq!(notifications, ["checks_failed"]);
    let link_revision = failure.link_revision();
    let again = process
        .storage_handle
        .claim_pull_request_notification(
            "t1",
            NotificationKey {
                link_revision,
                transition_seq: seq,
                kind: "checks_failed".into(),
            },
        )
        .unwrap();
    assert!(!again, "the service already claimed it");
}

// Given: tracked threads / When: the service runs a whole scenario / Then: it publishes only
// pull request events: no notice, message or wake reaches an agent
#[tokio::test(start_paused = true)]
async fn the_service_never_talks_to_an_agent() {
    let world = World::new();
    let mut process = world.process(enabled());
    process.source.push_ok(&key(1), open_running(1));
    process.source.push_ok(
        &key(1),
        fetched(1, facts(PullRequestState::Open, failing())),
    );
    process.link("t1", 1).await;
    pass(30).await;

    let events = process.quiet_raw_events().await;

    assert!(!events.is_empty());
    assert!(
        events
            .iter()
            .all(|event| matches!(event.kind, EventKind::PullRequest(_)))
    );
}
