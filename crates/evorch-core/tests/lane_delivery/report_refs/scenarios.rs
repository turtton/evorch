//! What each reference of a report resolves to when what it names is missing, changed, unreadable
//! or not this caller's to read. SQL and file edits only break rows and records.
use super::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use workbench_host::RefHookPoint;
use workbench_protocol::lane_management::{
    LaneManagementAction, LaneManagementOperationId, LaneManagementRequest, ManageLane,
};
use workbench_protocol::namespaces::lanes::{LaneDetail, LanesCommand};
use workbench_protocol::namespaces::pull_requests::UnlinkPullRequest;
use workbench_protocol::namespaces::{LanesReply, QuestionsReply};
use workbench_protocol::views::QuestionGroupContextView;
use workbench_protocol::wire::Revision;
use workbench_protocol::{PullRequestCardView, RefResolution, ReportRefView};

/// What [`World::refs`] resolves to while everything it names is intact.
const INTACT: [&str; 8] = [
    "image/png",
    "text/html",
    "NotFound",
    "NotFound",
    "#7",
    "Unlinked",
    "-",
    "-",
];

pub(super) fn shape(refs: &[ReportRefView]) -> Vec<String> {
    refs.iter()
        .map(|reference| match &reference.resolution {
            None => "-".into(),
            Some(RefResolution::Artifact { metadata }) => metadata.media_type.clone(),
            Some(RefResolution::PullRequest { card }) => format!("#{}", card.pull_request.number),
            Some(RefResolution::Unavailable { reason }) => format!("{reason:?}"),
            Some(other) => format!("{other:?}"),
        })
        .collect()
}

/// [`INTACT`] with the given places changed.
pub(super) fn intact_but(changed: &[(usize, &str)]) -> Vec<String> {
    let mut expected = INTACT.map(str::to_owned).to_vec();
    for (at, value) in changed {
        expected[*at] = (*value).into();
    }
    expected
}

pub(super) fn latest(detail: &LaneDetail) -> &[ReportRefView] {
    &detail.latest_report.as_ref().unwrap().artifact_refs
}

fn card(refs: &[ReportRefView], at: usize) -> &PullRequestCardView {
    match &refs[at].resolution {
        Some(RefResolution::PullRequest { card }) => card,
        other => panic!("{other:?}"),
    }
}

pub(super) fn detail_of(reply: ReplyResult) -> LaneDetail {
    match reply {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Lanes(LanesReply::Lane(detail)))) => {
            *detail
        }
        other => panic!("{other:?}"),
    }
}

pub(super) fn view_of(reply: ReplyResult) -> QuestionGroupContextView {
    match reply {
        ReplyResult::Success(ReplyPayload::Query(QueryReply::Questions(
            QuestionsReply::GroupContext(view),
        ))) => view,
        other => panic!("{other:?}"),
    }
}

fn assert_not_found(reply: ReplyResult) {
    match reply {
        ReplyResult::Error(error) => {
            assert_eq!(error.code, workbench_protocol::ErrorCode::NotFound);
        }
        other => panic!("{other:?}"),
    }
}

/// Runs `body` on a connection of its own while the single writer is paused, so that breaking a
/// row never takes the write lock from under what the runs are saving at the same time.
pub(super) fn while_paused<T>(
    writer: &storage::StorageHandle,
    database: &std::path::Path,
    body: impl FnOnce(&rusqlite::Connection) -> T,
) -> T {
    let (entered, paused) = std::sync::mpsc::channel();
    let (release, held) = std::sync::mpsc::channel();
    writer.pause_writer_for_test(entered, held).unwrap();
    paused.recv().unwrap();
    let result = body(&rusqlite::Connection::open(database).unwrap());
    release.send(()).unwrap();
    result
}

pub(super) fn lane_query(lane_id: &str) -> Query {
    Query::Lanes(LanesQuery::GetLane {
        lane_id: workbench_protocol::lane_attention::LaneId::new(lane_id).unwrap(),
    })
}

pub(super) fn context_query(thread: &str, group_id: &str) -> Query {
    Query::Questions(QuestionsQuery::GetQuestionGroupContext(
        QuestionGroupContextQuery {
            thread: ThreadId::new(thread).unwrap(),
            group_id: QuestionGroupId::new(group_id).unwrap(),
        },
    ))
}

impl World {
    pub(super) fn config_dir(&self) -> PathBuf {
        self.core._dir.path().canonicalize().unwrap()
    }

    pub(super) fn database_path(&self) -> PathBuf {
        self.config_dir().join("evorch-events.db")
    }

    pub(super) fn database(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.database_path()).unwrap()
    }

    /// Changes rows while the core's writer is paused; see [`while_paused`].
    pub(super) fn broken<T>(&self, body: impl FnOnce(&rusqlite::Connection) -> T) -> T {
        while_paused(self.core.boot.storage_writer(), &self.database_path(), body)
    }

    pub(super) fn execute(&self, sql: &str, params: impl rusqlite::Params) {
        self.broken(|db| assert!(db.execute(sql, params).unwrap() > 0, "{sql}"));
    }

    pub(super) async fn detail(&self) -> LaneDetail {
        detail_of(self.core.lane_read(&self.l1.lane_id).await)
    }

    async fn detail_shape(&self) -> Vec<String> {
        shape(latest(&self.detail().await))
    }

    pub(super) async fn context(&self, thread: &str, group_id: &str) -> QuestionGroupContextView {
        view_of(self.core.context_read(thread, group_id).await)
    }

    pub(super) fn manage(&self, operation: &str, revision: Revision, action: LaneManagementAction) {
        let lane_id = workbench_protocol::lane_attention::LaneId::new(&self.l1.lane_id).unwrap();
        let family_revision = matches!(action, LaneManagementAction::Reattach { .. }).then(|| {
            let QueryReply::Lanes(LanesReply::LaneManagement(state)) = self.core.query(
                "management",
                Query::Lanes(LanesQuery::GetLaneManagement {
                    lane_id: lane_id.clone(),
                }),
            ) else {
                panic!("the management state was expected");
            };
            state.family_revision.unwrap()
        });
        let envelope = RequestEnvelope {
            request_id: RequestId::new(operation).unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body: RequestBody::Command(Command::Lanes(LanesCommand::ManageLane(ManageLane {
                request: LaneManagementRequest {
                    operation_id: LaneManagementOperationId::new(operation).unwrap(),
                    lane_id,
                    expected_management_revision: revision,
                    action,
                },
                expected_family_revision: family_revision,
            }))),
        };
        // Only a person at a desktop or web surface gives a lane a lead.
        let reply = self.core.backend.request(
            envelope,
            Provenance::human(Surface::Desktop, ClientId::new("client").unwrap()),
        );
        assert!(
            matches!(reply.result, ReplyResult::Success(_)),
            "{:?}",
            reply.result
        );
    }

    /// L1's root asks and its lead hands the question to the person.
    pub(super) async fn routed_question(&mut self) -> event_bus::UserQuestion {
        let asked = self.ask(self.l1.root_run_id, "routed", "Routed?").await;
        self.core
            .call(
                self.lead,
                "route",
                "lane_answer",
                json!({
                    "group_id": asked.group_id,
                    "management_revision": asked.management_revision.unwrap(),
                    "routing_revision": asked.routing_revision,
                    "operation_id": "route",
                    "action": {"kind": "route_to_user", "note": "your call"},
                }),
            )
            .await;
        asked
    }

    /// L1's root asks while nobody manages the lane, so it asks the person; the lane then returns
    /// to the same lead.
    async fn detached_question(&mut self) -> event_bus::UserQuestion {
        let revision = self.detail().await.summary.management_revision;
        self.manage("detach", revision, LaneManagementAction::Detach);
        let asked = self.ask(self.l1.root_run_id, "direct", "Direct?").await;
        assert_eq!(
            asked.responder,
            Some(event_bus::lane::QuestionResponder::User)
        );
        let revision = self.detail().await.summary.management_revision;
        self.manage(
            "reattach",
            revision,
            LaneManagementAction::Reattach {
                lead_thread_id: ThreadId::new(LEAD).unwrap(),
                expected_lead_root_run_id: workbench_protocol::ids::RunId::new(
                    self.lead.to_string(),
                )
                .unwrap(),
            },
        );
        asked
    }

    /// The person unlinks `owner/repo#number` from L1; returns once the link has ended.
    pub(super) async fn unlink(&mut self, operation: &str, number: u64) {
        let thread = self.l1.thread_id.clone();
        let active = |core: &Core| {
            let PullRequestsReply::Thread(view) = core.pull_requests(&thread) else {
                panic!("a thread view was expected");
            };
            let link = view
                .links
                .iter()
                .find(|link| link.link.pull_request.number == number)
                .map(|link| link.link.link_revision);
            (view.lifecycle_revision, link)
        };
        let mut client = self.core.client();
        let (expected_revision, link_revision) = active(&self.core);
        self.core.request(
            operation,
            RequestBody::Command(Command::PullRequests(
                PullRequestsCommand::UnlinkPullRequest(UnlinkPullRequest {
                    operation_id: OperationId::new(operation).unwrap(),
                    thread: ThreadId::new(&thread).unwrap(),
                    expected_revision,
                    link_revision: Some(link_revision.expect("an active link")),
                }),
            )),
        );
        while active(&self.core).1.is_some() {
            client
                .until("a pull request change", |event| {
                    matches!(event, workbench_protocol::events::UiEvent::PullRequests(_))
                        .then_some(())
                })
                .await;
        }
    }

    pub(super) async fn link_l1(&mut self, answer: FetchedPullRequest) {
        let thread = self.l1.thread_id.clone();
        self.core.link(&self.source, &thread, answer).await;
    }

    /// Counts the artifact records read from now on.
    pub(super) fn count_loads(&self) -> Arc<AtomicUsize> {
        let loads = Arc::new(AtomicUsize::new(0));
        let counted = loads.clone();
        self.core
            .boot
            .host
            .lock()
            .unwrap()
            .set_ref_hook_for_test(Some(Arc::new(move |point| {
                if point == RefHookPoint::BeforeLoad {
                    counted.fetch_add(1, Ordering::SeqCst);
                }
            })));
        loads
    }

    pub(super) async fn shutdown(self) {
        let World { mut core, .. } = self;
        core.boot.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_reference_is_unavailable_alone() {
    let mut world = World::open().await;
    let detail = world.detail().await;
    let refs = latest(&detail);
    assert_eq!(shape(refs), intact_but(&[]));
    for (at, title) in [(0, "shot.png"), (1, "page.html")] {
        let Some(RefResolution::Artifact { metadata }) = &refs[at].resolution else {
            panic!("an artifact was expected");
        };
        assert_eq!(metadata.title, title);
    }
    let found = card(refs, 4);
    assert_eq!(found.head_branch.as_deref(), Some("feature"));
    assert_eq!(found.base_branch.as_deref(), Some("main"));
    assert!(found.state.is_some() && found.review.is_some() && found.checks.is_some());

    // The record of the PNG no longer matches what was indexed, field by field, then is gone.
    let record = world
        .config_dir()
        .join("artifacts/meta")
        .join(format!("{}.json", world.png));
    let written = std::fs::read(&record).unwrap();
    for (field, value) in [
        ("sha256", "b".repeat(64)),
        ("thread_id", world.l2.thread_id.clone()),
        ("run_id", world.l2.root_run_id.to_string()),
        ("media_type", "application/zip".into()),
    ] {
        let mut changed: Value = serde_json::from_slice(&written).unwrap();
        assert!(changed.get(field).is_some(), "{field}");
        changed[field] = value.into();
        std::fs::write(&record, changed.to_string()).unwrap();
        assert_eq!(
            world.detail_shape().await,
            intact_but(&[(0, "Unverified")]),
            "{field}"
        );
    }
    std::fs::remove_file(&record).unwrap();
    assert_eq!(world.detail_shape().await, intact_but(&[(0, "Unverified")]));
    std::fs::write(&record, &written).unwrap();
    assert_eq!(world.detail_shape().await, intact_but(&[]));

    world.unlink("unlink-7", 7).await;
    assert_eq!(world.detail_shape().await, intact_but(&[(4, "Unlinked")]));
    // The old snapshot still has a state. Wait for the relink's title, stored with its
    // checks, so the fetch cannot overwrite the corruption below.
    let mut relink = fetched(7);
    relink.display.title =
        Some(storage::pull_requests::DisplayTitle::from_untrusted("Relinked").unwrap());
    world.link_l1(relink).await;
    assert_eq!(world.detail_shape().await, intact_but(&[]));

    let checks: String = world
        .database()
        .query_row(
            "SELECT checks_json FROM pull_request_snapshots WHERE number = 7",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let set_checks = "UPDATE pull_request_snapshots SET checks_json = ?1 WHERE number = 7";
    world.execute(set_checks, ["x"]);
    assert_eq!(world.detail_shape().await, intact_but(&[(4, "Unreadable")]));
    world.execute(set_checks, [checks]);

    // A database that cannot be read fails the whole read.
    let rename = |from: &str, to: &str| {
        world
            .broken(|db| db.execute_batch(&format!("ALTER TABLE {from} RENAME TO {to}")))
            .unwrap();
    };
    rename("artifact_refs", "artifact_refs_hidden");
    let ReplyResult::Error(failed) = world.core.lane_read(&world.l1.lane_id).await else {
        panic!("the read must fail");
    };
    assert_eq!(
        failed.code,
        workbench_protocol::ErrorCode::StorageUnavailable
    );
    rename("artifact_refs_hidden", "artifact_refs");
    assert_eq!(world.detail_shape().await, intact_but(&[]));

    // Long branch names are cut.
    let mut long = fetched(10);
    long.facts.head_branch = "\u{1d538}".repeat(255);
    long.facts.base_branch = "b".repeat(255);
    world.link_l1(long).await;
    world
        .report(
            "report-long",
            json!([{"kind": "pull_request", "repo": "owner/repo", "number": 10}]),
        )
        .await;
    let detail = world.detail().await;
    let found = card(latest(&detail), 0);
    let head = found.head_branch.as_deref().unwrap();
    assert!(head.len() <= 256 && head.ends_with('…'), "{head}");
    assert_eq!(found.base_branch, Some("b".repeat(255)));
    assert_eq!(found.diff_totals, None);

    // A pull request never fetched has a card without facts, and a card without stored diff
    // totals carries none, not even zeros.
    let gate = world.source.push_gate(&key(9));
    world.core.send_link(&world.l1.thread_id, 9);
    world
        .report(
            "report-unfetched",
            json!([{"kind": "pull_request", "repo": "owner/repo", "number": 9}]),
        )
        .await;
    let detail = world.detail().await;
    let found = card(latest(&detail), 0);
    assert_eq!(
        (
            &found.title,
            &found.head_branch,
            &found.state,
            &found.checks
        ),
        (&None, &None, &None, &None)
    );
    let sent = serde_json::to_string(&detail).unwrap();
    for field in [
        "diff_totals",
        "additions",
        "deletions",
        "changed_files",
        "\"files\"",
    ] {
        assert!(!sent.contains(field), "{field}");
    }
    drop(gate);
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_group_the_person_can_see_shows_its_resolved_references() {
    let mut world = World::open().await;
    let thread = world.l1.thread_id.clone();
    let routed = world.routed_question().await;
    let direct = world.detached_question().await;
    let own = world.ask(world.lead, "own", "Lead's own?").await;

    assert_eq!(world.detail_shape().await, intact_but(&[]));
    for group in [&routed, &direct] {
        // The desktop and Web boundaries are compared by the read itself.
        let view = world.context(&thread, &group.group_id).await;
        assert_eq!(view.reports.len(), 1, "{}", group.body);
        assert_eq!(shape(&view.reports[0].refs), intact_but(&[]));
    }
    let view = world.context(LEAD, &own.group_id).await;
    assert!(view.reports.is_empty());

    // A stored branch name the wire cannot carry makes only that card unreadable.
    world.execute(
        "UPDATE pull_request_snapshots SET head_branch = 'feat' || char(10) || 'x' \
         WHERE number = 7",
        [],
    );
    let unreadable = intact_but(&[(4, "Unreadable")]);
    assert_eq!(world.detail_shape().await, unreadable);
    let view = world.context(&thread, &routed.group_id).await;
    assert_eq!(shape(&view.reports[0].refs), unreadable);
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_of_the_wrong_type_makes_its_reference_unreadable() {
    let world = World::open().await;
    world.execute(
        "UPDATE artifact_refs SET recorded_at_ns = 'x' WHERE artifact_id = ?1",
        [&world.png],
    );
    assert_eq!(world.detail_shape().await, intact_but(&[(0, "Unreadable")]));
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_is_denied_artifacts_without_reading_a_file() {
    let mut world = World::open().await;
    let thread = world.l1.thread_id.clone();
    let routed = world.routed_question().await;
    let loads = world.count_loads();
    let denied = intact_but(&[(0, "Denied"), (1, "Denied"), (2, "Denied"), (3, "Denied")]);
    let lead = workbench_protocol::ids::RunId::new(world.lead.to_string()).unwrap();
    let as_lead = |query: Query| {
        let envelope = RequestEnvelope {
            request_id: RequestId::new("agent").unwrap(),
            session_id: SessionId::new("session").unwrap(),
            body: RequestBody::Query(query),
        };
        world
            .core
            .backend
            .request(envelope, Provenance::agent(lead.clone()))
            .result
    };
    let detail = detail_of(as_lead(lane_query(&world.l1.lane_id)));
    assert_eq!(shape(latest(&detail)), denied);
    let view = view_of(as_lead(context_query(&thread, &routed.group_id)));
    assert_eq!(shape(&view.reports[0].refs), denied);
    assert_eq!(loads.load(Ordering::SeqCst), 0);
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_row_broken_between_the_two_phases_shows_on_the_next_read() {
    let world = World::open().await;
    let query = lane_query(&world.l1.lane_id);
    // One boundary only: the other would be a second read, after the rows broke.
    let read = || match world.core.query("lane", query.clone()) {
        QueryReply::Lanes(LanesReply::Lane(detail)) => latest(&detail).to_vec(),
        other => panic!("{other:?}"),
    };
    let before = read();
    let database = world.database_path();
    let writer = world.core.boot.storage_writer().clone();
    let png = world.png.clone();
    let phases = Arc::new(AtomicUsize::new(0));
    let counted = phases.clone();
    world
        .core
        .boot
        .host
        .lock()
        .unwrap()
        .set_ref_hook_for_test(Some(Arc::new(move |point| {
            if point != RefHookPoint::BetweenPhases || counted.fetch_add(1, Ordering::SeqCst) > 0 {
                return;
            }
            while_paused(&writer, &database, |database| {
                database
                    .execute(
                        "UPDATE artifact_refs SET recorded_at_ns = 'x' WHERE artifact_id = ?1",
                        [&png],
                    )
                    .unwrap();
                database
                    .execute(
                        "UPDATE pull_request_snapshots SET checks_json = 'x' WHERE number = 7",
                        [],
                    )
                    .unwrap();
            });
        })));
    assert_eq!(read(), before);
    assert_eq!(phases.load(Ordering::SeqCst), 1);
    assert_eq!(
        shape(&read()),
        intact_but(&[(0, "Unreadable"), (4, "Unreadable")])
    );
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_lane_thread_takes_only_its_own_lane_with_it() {
    let mut world = World::open().await;
    let thread = world.l1.thread_id.clone();
    let routed = world.routed_question().await;
    let other = world.other.clone();
    world
        .core
        .call(
            world.l2.root_run_id,
            "l2-report",
            "lane_report",
            json!({"status": "ready", "summary": REPORT, "artifact_refs": [
                {"kind": "artifact", "id": other},
                {"kind": "pull_request", "repo": "owner/repo", "number": 8},
            ]}),
        )
        .await;
    world.execute(
        "INSERT INTO thread_tombstones (thread_id, family_key, deleted_at_ns) VALUES (?1, 'f', 1)",
        [&thread],
    );
    assert_not_found(world.core.lane_read(&world.l1.lane_id).await);
    assert_not_found(world.core.context_read(&thread, &routed.group_id).await);
    let detail = detail_of(world.core.lane_read(&world.l2.lane_id).await);
    assert_eq!(shape(latest(&detail)), ["text/html", "#8"]);
    // A deleted thread's run cannot be shut down as a live one.
    world.execute(
        "DELETE FROM thread_tombstones WHERE thread_id = ?1",
        [&thread],
    );
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_artifact_named_by_two_reports_is_read_once_per_request() {
    let mut world = World::open().await;
    let thread = world.l1.thread_id.clone();
    let routed = world.routed_question().await;
    let png = world.png.clone();
    world
        .report("report-again", json!([{"kind": "artifact", "id": png}]))
        .await;
    let loads = world.count_loads();
    for read in 1..=2 {
        let QueryReply::Questions(QuestionsReply::GroupContext(view)) = world
            .core
            .query("context", context_query(&thread, &routed.group_id))
        else {
            panic!("a group context was expected");
        };
        assert_eq!(view.reports.len(), 2);
        assert_eq!(view.reports[1].refs[0], view.reports[0].refs[0]);
        assert_eq!(shape(&view.reports[1].refs), ["image/png"]);
        // The PNG and the HTML, each once, however many reports name them.
        assert_eq!(loads.load(Ordering::SeqCst), 2 * read);
    }
    world.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_claim_the_wire_cannot_carry_is_counted_and_never_looked_up() {
    let mut world = World::open().await;
    let thread = world.l1.thread_id.clone();
    let routed = world.routed_question().await;
    // Cut to the view's 512 bytes, the padded repository would read as the linked one.
    let padded = format!("{:<512}x", "owner/repo");
    let claims = json!([
        {"kind": "artifact", "id": world.png},
        {"kind": "artifact", "id": ""},
        {"kind": "pull_request", "repo": "owner/repo", "number": 7},
        {"kind": "pull_request", "repo": "", "number": 7},
        "",
        {"kind": "pull_request", "repo": padded, "number": 7},
        {"kind": "path", "path": "docs/out.txt"},
        {"kind": "url", "url": "https://example.invalid/page"},
        {"kind": "artifact", "id": world.other},
    ]);
    // Stored reports are immutable, so the guard is lifted to break this one.
    world.broken(|database| {
        let guards: Vec<(String, String)> = database
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = 'lane_reports'")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        for (name, _) in &guards {
            database
                .execute_batch(&format!("DROP TRIGGER {name}"))
                .unwrap();
        }
        let changed = database
            .execute(
                "UPDATE lane_reports SET artifact_refs_json = ?1 WHERE lane_id = ?2",
                [claims.to_string(), world.l1.lane_id.clone()],
            )
            .unwrap();
        assert!(changed > 0);
        for (_, sql) in &guards {
            database.execute_batch(sql).unwrap();
        }
    });
    let expected = ["image/png", "#7", "-", "-"];
    let detail = world.detail().await;
    let report = detail.latest_report.as_ref().unwrap();
    assert_eq!(shape(&report.artifact_refs), expected);
    assert_eq!(report.unreadable_refs, 4);
    let view = world.context(&thread, &routed.group_id).await;
    assert_eq!(shape(&view.reports[0].refs), expected);
    assert_eq!(view.reports[0].unreadable_refs, 4);
    world.shutdown().await;
}
