//! A report's pull request is the lane thread's own active link, read in the same snapshot as the
//! report itself.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use storage::pull_requests::{
    DiffTotals, DisplayTitle, LinkPullRequest, PullRequestDisplay, PullRequestFacts,
    PullRequestKey, PullRequestState, ReviewDecision,
};
use workbench_host::RefHookPoint;
use workbench_protocol::ids::QuestionGroupId;
use workbench_protocol::namespaces::pull_requests::{DiffTotalsView, MAX_LINKS};
use workbench_protocol::namespaces::{QuestionGroupContextQuery, QuestionsQuery, QuestionsReply};
use workbench_protocol::{PullRequestCardView, RefResolution, RefUnavailableReason};

const UNLINKED: RefResolution = RefResolution::Unavailable {
    reason: RefUnavailableReason::Unlinked,
};

fn key() -> PullRequestKey {
    PullRequestKey::github("owner/repo", 5).unwrap()
}

fn revision_of(f: &Fixture, thread: &str) -> u64 {
    f.runtime
        .with_storage_reader(|db| db.pull_request_thread_state(thread))
        .unwrap()
        .unwrap()
        .lifecycle_revision
}

fn link(f: &Fixture, thread: &str) {
    link_to(f, thread, key());
}

fn link_to(f: &Fixture, thread: &str, key: PullRequestKey) {
    f.storage
        .handle()
        .link_pull_request(LinkPullRequest {
            thread_id: thread.into(),
            key,
            expected_revision: revision_of(f, thread),
            at_ns: 1,
        })
        .unwrap();
}

fn unlink(f: &Fixture, thread: &str) {
    f.storage
        .handle()
        .unlink_pull_request(thread, revision_of(f, thread), None, 2)
        .unwrap();
}

fn fetch(storage: &storage::StorageHandle, title: &str) {
    fetch_as(storage, title, PullRequestState::Open, None);
}

fn fetch_as(
    storage: &storage::StorageHandle,
    title: &str,
    state: PullRequestState,
    diff_totals: Option<DiffTotals>,
) {
    let sequence = storage.begin_pull_request_fetch(&key()).unwrap();
    storage
        .commit_pull_request_fetch_with_display(
            &key(),
            sequence,
            PullRequestFacts {
                state,
                base_branch: "main".into(),
                head_repository: None,
                head_branch: "feature".into(),
                head_sha: "a".repeat(40),
                checks: Vec::new(),
                checks_complete: true,
                review_decision: ReviewDecision::None,
            },
            PullRequestDisplay {
                title: DisplayTitle::from_untrusted(title),
                body: None,
                diff_totals,
            },
            3,
        )
        .unwrap();
}

/// A host whose directory knows the fixture's project, so its conversations' questions are
/// listed.
fn host_with_project(runtime: &AgentRuntime, dir: &std::path::Path) -> CommandHost {
    let mut projects = StaticProjects::default();
    projects.insert(&common::project(), dir.to_path_buf());
    host_for(runtime, dir).with_projects(projects)
}

/// Lane L1 reports the pull request before and after it asks, then is detached, so its question
/// is the user's. Returns what reads that group's context.
fn asked_group(f: &mut Fixture) -> QuestionGroupContextQuery {
    f.host = host_with_project(&f.runtime, f.dir.path());
    let lane = f.lanes[0].lane_id.clone();
    let revision = f.lane_detail(&lane).summary.management_revision.0;
    let report = |summary: &str, at_ns: i64| {
        f.storage
            .handle()
            .append_lane_report(
                &lane,
                revision,
                report_input(
                    summary,
                    json!([{"kind": "pull_request", "repo": "owner/repo", "number": 5}]),
                    &[],
                ),
                at_ns,
            )
            .unwrap();
    };
    report("before", 1);
    let prompt = event_bus::QuestionPrompt {
        heading: "Scope".into(),
        body: "Which scope?".into(),
        options: Vec::new(),
        blocking: true,
    };
    let storage::lane_delivery::LaneQuestionCreated::Created(questions) = f
        .runtime
        .request_user_questions(f.lanes[0].root_run_id, "Decide".into(), vec![prompt])
        .unwrap()
    else {
        panic!("capacity");
    };
    report("after", i64::MAX - 10);
    f.host
        .handle_query(
            &SessionId::new("wire").unwrap(),
            &Query::Lanes(LanesQuery::GetLane {
                lane_id: LaneId::new(&lane).unwrap(),
            }),
            &common::web(),
        )
        .unwrap();
    QuestionGroupContextQuery {
        thread: ThreadId::new(&f.lanes[0].thread_id).unwrap(),
        group_id: QuestionGroupId::new(questions[0].group_id.clone()).unwrap(),
    }
}

fn detach(f: &mut Fixture) {
    let lane = f.lanes[0].lane_id.clone();
    let revision = f.lane_detail(&lane).summary.management_revision.0;
    let command = f.manage(0, "detach", revision, LaneManagementAction::Detach);
    f.host.handle_command(command, common::web()).unwrap();
}

/// What the pull request of each report of the group resolved to.
fn context(f: &Fixture, group: &QuestionGroupContextQuery) -> Vec<RefResolution> {
    let query = Query::Questions(QuestionsQuery::GetQuestionGroupContext(group.clone()));
    let QueryReply::Questions(QuestionsReply::GroupContext(view)) = f.query(query).unwrap() else {
        panic!("a group context was expected");
    };
    view.reports
        .iter()
        .map(|report| report.refs[0].resolution.clone().unwrap())
        .collect()
}

fn detail(f: &Fixture) -> RefResolution {
    let report = f.lane_detail(&f.lanes[0].lane_id).latest_report.unwrap();
    report.artifact_refs[0].resolution.clone().unwrap()
}

fn card(resolution: &RefResolution) -> &PullRequestCardView {
    match resolution {
        RefResolution::PullRequest { card } => card,
        other => panic!("{other:?}"),
    }
}

/// The revision of the link that the group's two reports and the lane detail all name.
fn linked_revision(f: &Fixture, group: &QuestionGroupContextQuery) -> u64 {
    let mut resolutions = context(f, group);
    assert_eq!(resolutions.len(), 2);
    resolutions.push(detail(f));
    let revision = card(&resolutions[0]).link_revision.0;
    for resolution in &resolutions {
        assert_eq!(card(resolution).link_revision.0, revision);
    }
    revision
}

fn assert_unlinked(f: &Fixture, group: &QuestionGroupContextQuery) {
    assert_eq!(context(f, group), [UNLINKED, UNLINKED]);
    assert_eq!(detail(f), UNLINKED);
}

/// The same files under a new core. The runs are stopped first; stopping one that already
/// ended changes nothing.
async fn restart(f: Fixture) -> Fixture {
    for run in f.runtime.list_agents() {
        f.runtime.cancel(run.run_id).unwrap();
        f.runtime.wait(run.run_id).await.unwrap();
    }
    let Fixture {
        dir,
        storage,
        runtime,
        host,
        model,
        lead,
        lanes,
    } = f;
    drop((host, runtime, model, storage));
    let (runtime, model, storage) = common::runtime_with_held_model(dir.path());
    let host = host_with_project(&runtime, dir.path());
    Fixture {
        dir,
        storage,
        runtime,
        host,
        model,
        lead,
        lanes,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reported_pull_request_resolves_only_while_its_own_lane_thread_links_it() {
    let mut f = Fixture::new(2).await;
    let group = asked_group(&mut f);
    detach(&mut f);
    let lane = f.lanes[0].thread_id.clone();

    link(&f, &lane);
    let first = linked_revision(&f, &group);
    unlink(&f, &lane);
    assert_unlinked(&f, &group);
    link(&f, &lane);
    assert!(linked_revision(&f, &group) > first);
    unlink(&f, &lane);
    link(&f, "lead");
    link(&f, &f.lanes[1].thread_id);
    assert_unlinked(&f, &group);

    let f = restart(f).await;
    assert_unlinked(&f, &group);
    link(&f, &lane);
    let again = linked_revision(&f, &group);
    let f = restart(f).await;
    assert_eq!(linked_revision(&f, &group), again);
}

/// Unlinks and stores a newer title, between the read of the link and of the pull request.
fn change_during_the_read(f: &mut Fixture) -> Arc<AtomicUsize> {
    let thread = f.lanes[0].thread_id.clone();
    let revision = revision_of(f, &thread);
    let storage = f.storage.handle();
    let db = storage::StorageConfig {
        db_path: f.dir.path().join("host.db"),
        ..Default::default()
    };
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = runs.clone();
    f.host.set_ref_hook_for_test(Some(Arc::new(move |point| {
        if point != RefHookPoint::AfterLinkRead || counted.fetch_add(1, Ordering::SeqCst) > 0 {
            return;
        }
        let (storage, db, thread) = (storage.clone(), db.clone(), thread.clone());
        std::thread::spawn(move || {
            storage
                .unlink_pull_request(&thread, revision, None, 4)
                .unwrap();
            fetch(&storage, "second title");
            let fresh = storage::Database::open(&db).unwrap();
            let state = fresh.pull_request_thread_state(&thread).unwrap();
            assert!(state.active_links.is_empty(), "the unlink is committed");
            let stored = fresh.pull_request_snapshot(&key()).unwrap().unwrap();
            assert_eq!(stored.display.title.unwrap().as_str(), "second title");
        })
        .join()
        .unwrap();
    })));
    runs
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_shows_one_commit_although_the_link_and_pull_request_change_under_it() {
    let mut f = Fixture::new(1).await;
    let group = asked_group(&mut f);
    detach(&mut f);
    let lane = f.lanes[0].thread_id.clone();
    for context_read in [false, true] {
        link(&f, &lane);
        fetch(&f.storage.handle(), "first title");
        let runs = change_during_the_read(&mut f);
        let read = if context_read {
            context(&f, &group)
        } else {
            vec![detail(&f)]
        };
        for resolution in &read {
            assert_eq!(card(resolution).title.as_deref(), Some("first title"));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        f.host.set_ref_hook_for_test(None);
        assert_eq!(detail(&f), UNLINKED);
    }
    f.stop().await;
}

const TOTALS: DiffTotals = DiffTotals::Counts {
    changed_files: 12,
    additions: 340,
    deletions: 56,
};
const SENT_TOTALS: DiffTotalsView = DiffTotalsView::Counts {
    changed_files: 12,
    additions: 340,
    deletions: 56,
};

/// Stores a value that is not a count in the reported pull request's totals, while the single
/// writer is paused so that no run waits for the lock.
fn break_stored_totals(f: &Fixture) {
    let (entered, paused) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    f.storage
        .handle()
        .pause_writer_for_test(entered, held)
        .unwrap();
    paused.recv().unwrap();
    let broken = rusqlite::Connection::open(f.dir.path().join("host.db"))
        .unwrap()
        .execute(
            "UPDATE pull_request_snapshots SET diff_additions = 'x' WHERE number = 5",
            [],
        )
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(broken, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_card_carries_the_stored_diff_totals_or_says_they_cannot_be_read() {
    let mut f = Fixture::new(1).await;
    let group = asked_group(&mut f);
    detach(&mut f);
    let lane = f.lanes[0].thread_id.clone();
    assert_eq!(detail(&f), UNLINKED);
    link(&f, &lane);
    assert_eq!(card(&detail(&f)).diff_totals, None, "never fetched");

    let writer = f.storage.handle();
    fetch_as(&writer, "title", PullRequestState::Open, Some(TOTALS));
    let intact = card(&detail(&f)).clone();
    assert_eq!(intact.diff_totals, Some(SENT_TOTALS));
    // The snapshot the thread's own pull request card is projected from.
    let stored = f
        .runtime
        .with_storage_reader(|db| db.pull_request_snapshot(&key()))
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(stored.display.diff_totals, Some(TOTALS));
    for resolution in context(&f, &group) {
        assert_eq!(card(&resolution).diff_totals, Some(SENT_TOTALS));
    }

    break_stored_totals(&f);
    assert_eq!(
        card(&detail(&f)),
        &PullRequestCardView {
            diff_totals: Some(DiffTotalsView::Unreadable {}),
            ..intact.clone()
        }
    );

    fetch_as(&writer, "title", PullRequestState::Open, Some(TOTALS));
    assert_eq!(card(&detail(&f)), &intact, "the next read shows the repair");
    fetch(&writer, "title");
    assert_eq!(
        card(&detail(&f)),
        &PullRequestCardView {
            diff_totals: None,
            ..intact
        }
    );
    f.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_the_thread_list_leaves_out_still_says_its_totals_cannot_be_read() {
    let mut f = Fixture::new(1).await;
    asked_group(&mut f);
    detach(&mut f);
    let lane = f.lanes[0].thread_id.clone();
    link(&f, &lane);
    // Merged, so that the list cannot bring it back as an older open pull request.
    fetch_as(
        &f.storage.handle(),
        "oldest",
        PullRequestState::Merged,
        Some(TOTALS),
    );
    break_stored_totals(&f);
    for number in 0..MAX_LINKS as u64 {
        link_to(
            &f,
            &lane,
            PullRequestKey::github("owner/repo", 100 + number).unwrap(),
        );
    }

    // The list `ThreadPullRequest::links` is projected from.
    let listed = f
        .runtime
        .with_storage_reader(|db| db.pull_request_links_view(&lane, None, MAX_LINKS, 256))
        .unwrap()
        .unwrap();
    assert_eq!(listed.total, MAX_LINKS as u64 + 1);
    assert_eq!(listed.links.len(), MAX_LINKS);
    assert!(listed.links.iter().all(|row| row.link.key != key()));

    let resolution = detail(&f);
    let found = card(&resolution);
    assert_eq!(found.diff_totals, Some(DiffTotalsView::Unreadable {}));
    assert_eq!(found.title.as_deref(), Some("oldest"));
    f.stop().await;
}
