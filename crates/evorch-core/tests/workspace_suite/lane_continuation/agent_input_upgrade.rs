//! A core that starts over a database from before agent input rows (migration v123): the chat
//! root, a waiting child and a lane take their next turn, the lane still reports to its lead,
//! and the rebuilt index reads what the transcript showed while it was being rebuilt.
use super::*;
use storage::history::build::{BuildBudget, Clock};
use workbench_protocol::namespaces::{ConversationQuery, ConversationReply};
use workbench_protocol::queries::{HistoryDirection, ReadCommittedHistory};
use workbench_protocol::views::{AgentInputKind, CommittedMessage, MessageRole};

struct FrozenClock;
impl Clock for FrozenClock {
    fn now_ns(&self) -> i64 {
        0
    }
}

fn sql(root: &std::path::Path) -> rusqlite::Connection {
    rusqlite::Connection::open(root.join("evorch-events.db")).unwrap()
}

fn number(db: &rusqlite::Connection, query: &str) -> i64 {
    db.query_row(query, [], |row| row.get(0)).unwrap()
}

fn call(name: &str, input: serde_json::Value) -> ContentBlock {
    ContentBlock::ToolUse {
        id: format!("{name}-call"),
        name: name.into(),
        input,
    }
}

fn history_query(thread: &str, run: Option<RunId>) -> RequestBody {
    RequestBody::Query(Query::Conversation(
        ConversationQuery::ReadCommittedHistory(ReadCommittedHistory {
            direction: HistoryDirection::Forward,
            thread: ThreadId::new(thread).unwrap(),
            run: run.map(|run| workbench_protocol::ids::RunId::new(run.to_string()).unwrap()),
            page: Default::default(),
        }),
    ))
}

impl Core {
    pub(super) fn history(&self, thread: &str, run: Option<RunId>) -> Vec<CommittedMessage> {
        let reply = self.request("history", history_query(thread, run));
        let ReplyPayload::Query(QueryReply::Conversation(ConversationReply::CommittedHistory(
            page,
        ))) = reply
        else {
            panic!("expected a history page");
        };
        assert!(page.next_cursor.is_none(), "the fixture fits one page");
        page.items
    }

    fn history_fails(&self, thread: &str) -> bool {
        let reply = self.backend.request(
            RequestEnvelope {
                request_id: RequestId::new("history-of-a-broken-thread").unwrap(),
                session_id: SessionId::new("session").unwrap(),
                body: history_query(thread, None),
            },
            Provenance::human(Surface::Cli, ClientId::new("client").unwrap()),
        );
        matches!(reply.result, ReplyResult::Error(_))
    }

    /// Waits for the child `parent` delegates to, until it and its parent are both idle.
    pub(super) async fn idle_child_of(&mut self, parent: RunId) -> RunId {
        let parent = parent.to_string();
        let mut child = None;
        let mut idle = std::collections::HashSet::new();
        loop {
            match self.events.recv().await.unwrap().kind {
                EventKind::Lifecycle(LifecycleEvent::TaskPromptPublished {
                    run_id,
                    parent_run_id: Some(of),
                    ..
                }) if of == parent => child = Some(run_id),
                EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                    run_id,
                    to,
                    reason,
                    ..
                }) => {
                    assert_ne!(to, AgentRunPhase::Error, "{run_id} failed: {reason:?}");
                    if to == AgentRunPhase::Waiting {
                        idle.insert(run_id);
                    } else {
                        idle.remove(&run_id);
                    }
                }
                _ => {}
            }
            if let Some(child) = &child
                && idle.contains(child)
                && idle.contains(&parent)
            {
                return child.parse().unwrap();
            }
        }
    }

    /// Receives events until `run` was sent a request containing `needle` and its turn is over.
    /// A child restored by its parent's message ends after that turn instead of waiting again.
    pub(super) async fn turn_with(&mut self, run: RunId, needle: &str) {
        let run = run.to_string();
        loop {
            if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged {
                run_id,
                to,
                reason,
                ..
            }) = self.events.recv().await.unwrap().kind
            {
                assert_ne!(to, AgentRunPhase::Error, "{run_id} failed: {reason:?}");
                if run_id == run
                    && matches!(to, AgentRunPhase::Waiting | AgentRunPhase::Done)
                    && self.runs_that_saw(needle).contains(&run)
                {
                    return;
                }
            }
        }
    }
}

/// The role and source kind of the first row, which is the run's initial prompt.
fn first(rows: &[CommittedMessage]) -> (MessageRole, Option<AgentInputKind>) {
    (
        rows[0].role,
        rows[0].agent_input.as_ref().map(|input| input.kind),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chat_root_a_waiting_child_and_a_lane_resume_over_a_database_without_agent_input_rows() {
    let mut core = Core::open().await;
    let lead = core.send("lead", LEAD, ComposerRole::Orchestrator, "coordinate");
    core.phase(&[lead], AgentRunPhase::Waiting).await;
    core.script(
        lead,
        call(
            "delegate",
            serde_json::json!({"target":{"role":"worker"},"prompt":"Inspect the parser","background":true,"interactive":true}),
        ),
        "delegate the inspection",
    );
    let child = core.idle_child_of(lead).await;
    let lane = core
        .boot
        .runtime
        .open_lane(lead, "upgrade-lane", brief())
        .unwrap();
    let root = lane.root_run_id;
    core.phase(&[root], AgentRunPhase::Waiting).await;
    let broken = core.send("broken", "broken", ComposerRole::Orchestrator, "unreadable");
    core.phase(&[broken], AgentRunPhase::Waiting).await;
    let dir = core.stop().await;
    let config_dir = dir.path().canonicalize().unwrap();
    let runs = [lead, child, root];

    // PR-1 adds no writer, so the events and restore records above are those of the earlier
    // build; only its schema and index have to be put back.
    {
        let db = sql(&config_dir);
        db.execute_batch(include_str!("../../../../storage/undo/undo_v138.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v137.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v135.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v134.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v133.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v132.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v131.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v130.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v129.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v128.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v127.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v126.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v125.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v124.sql"))
            .unwrap();
        db.execute_batch(include_str!("../../../../storage/undo/undo_v123.sql"))
            .unwrap();
        db.execute_batch("PRAGMA user_version=122").unwrap();
        assert_eq!(
            number(&db, "SELECT reducer_version FROM history_control"),
            8
        );
        assert_eq!(
            number(
                &db,
                "SELECT COUNT(*) FROM sqlite_schema WHERE type='trigger' AND sql LIKE '%InputPresented%'"
            ),
            0
        );
        for run in runs {
            assert_eq!(
                number(
                    &db,
                    &format!("SELECT phase FROM history_run_state WHERE run_id='{run}'")
                ),
                0,
                "{run}"
            );
        }
        // One committed row of an unrelated thread no longer decodes.
        let changed = db
            .execute(
                "UPDATE events SET payload='{' WHERE run_id=?1 AND subkind='TaskPromptPublished'",
                [broken.to_string()],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }

    let mut core = Core::boot_in(dir, 0, None).await;
    {
        let db = sql(&core.config_dir);
        assert_eq!(
            number(&db, "PRAGMA user_version"),
            i64::from(*storage::supported_schema_versions().unwrap().end())
        );
        assert_eq!(
            number(&db, "SELECT reducer_version FROM history_control"),
            9
        );
    }
    // Read while the index is being rebuilt.
    let lead_early = core.history(LEAD, None);
    let child_early = core.history(LEAD, Some(child));
    let lane_early = core.history(&lane.thread_id, None);
    assert!(core.history_fails("broken"));
    assert_eq!(first(&lead_early), (MessageRole::User, None));
    assert_eq!(
        first(&child_early),
        (MessageRole::AgentInput, Some(AgentInputKind::TaskPrompt))
    );
    assert_eq!(
        first(&lane_early),
        (MessageRole::AgentInput, Some(AgentInputKind::LaneBrief))
    );

    let again = core.send("lead-again", LEAD, ComposerRole::Orchestrator, FOLLOW_UP);
    assert_eq!(again, lead);
    let lane_again = core.send(
        "lane-again",
        &lane.thread_id,
        ComposerRole::Worker,
        FOLLOW_UP,
    );
    assert_eq!(lane_again, root);
    core.phase(&[lead, root], AgentRunPhase::Waiting).await;
    core.script(
        lead,
        call(
            "send",
            serde_json::json!({"run_id":child.to_string(),"message":"continue the inspection"}),
        ),
        "tell the child",
    );
    core.turn_with(child, "continue the inspection").await;
    core.report_ready(root, "upgraded lane result");
    core.turn_with(lead, "upgraded lane result").await;

    let lead_later = core.history(LEAD, None);
    let child_later = core.history(LEAD, Some(child));
    let lane_later = core.history(&lane.thread_id, None);
    let dir = core.stop().await;
    {
        let db = storage::Database::open(&storage::StorageConfig {
            db_path: config_dir.join("evorch-events.db"),
            ..Default::default()
        })
        .unwrap();
        for run in runs {
            while !db
                .history_build_step(&run.to_string(), BuildBudget::default(), &FrozenClock)
                .unwrap()
                .ready
            {}
        }
        assert!(
            !db.history_build_step(&broken.to_string(), BuildBudget::default(), &FrozenClock)
                .is_ok_and(|progress| progress.ready),
            "the unreadable run is not published as rebuilt"
        );
        let db = sql(&config_dir);
        for run in runs {
            assert_eq!(
                number(
                    &db,
                    &format!(
                        "SELECT phase=2 AND source=applied FROM history_run_state WHERE run_id='{run}'"
                    )
                ),
                1,
                "{run}"
            );
        }
    }

    let core = Core::boot_in(dir, 0, None).await;
    for (thread, run, early, later) in [
        (LEAD, None, &lead_early, &lead_later),
        (LEAD, Some(child), &child_early, &child_later),
        (lane.thread_id.as_str(), None, &lane_early, &lane_later),
    ] {
        let indexed = core.history(thread, run);
        assert_eq!(
            core.boot.host.lock().unwrap().projection().history_route(),
            Some(workbench_host::queries::HistoryRoute::Indexed),
            "{thread} {run:?}"
        );
        assert_eq!(&indexed[..early.len()], &early[..], "{thread} {run:?}");
        assert_eq!(&indexed[..later.len()], &later[..], "{thread} {run:?}");
    }
    assert!(core.history_fails("broken"));
    core.stop().await;
}
