//! The trial reads of the `evaluation` area (list_evaluation_trials, get_evaluation_trial,
//! get_evaluation_transcript) over evaluation files on disk, through the host's query path: a
//! running trial is read while its database has a writer, a trial that is verifying is read
//! although its database writer is gone and its outcome is not written yet, and the thread a
//! group's notice names is found, not recorded, or could not be looked up.
#[path = "memory_reads/support.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use config::{EvalBudgetConfig, RoleBindingConfig};
use eval::driver::Status;
use eval::inspection::LaunchMonitor;
use eval::output::{self, BindingSummary, Manifest, Outcome, RunEntry, StartSummary};
use event_bus::{Event, LifecycleEvent, MessageEvent};
use serde_json::json;
use storage::{Storage, StorageConfig};
use support::{World, operation, ready, world};
use workbench_host::areas::{Areas, evaluation::EvaluationArea};
use workbench_protocol::WorkbenchError;
use workbench_protocol::errors::ErrorCode;
use workbench_protocol::ids::{EvaluationGroupId, EvaluationMemberId};
use workbench_protocol::management::ArtifactPresence;
use workbench_protocol::namespaces::diagnostics::ReadOutcome;
use workbench_protocol::namespaces::evaluation::{
    EvaluationGroupNotice, EvaluationMemberTrials, EvaluationNoticeThread, EvaluationQuery,
    EvaluationReply, EvaluationTranscriptCursor, EvaluationTranscriptKind,
    EvaluationTranscriptPage, EvaluationTrialRef, EvaluationTrialState, EvaluationTrialSummary,
    GetEvaluation, GetEvaluationTranscript, GetEvaluationTrial, ListEvaluationTrials,
};
use workbench_protocol::operation::OperationState;
use workbench_protocol::queries::{Query, QueryReply};

const GROUP: &str = "20261020-000000-abc123";
const MEMBER: &str = "member-a";

fn evaluation_world(monitor: Option<LaunchMonitor>) -> World {
    world(|parts| {
        let area = EvaluationArea::from_parts(
            parts.tasks,
            parts.projection.source("evaluation").unwrap(),
            parts.dir.join("eval"),
        )
        .with_database(parts.database.clone());
        Areas {
            evaluation: match monitor {
                Some(monitor) => area.with_monitor(monitor),
                None => area,
            },
            ..Default::default()
        }
    })
}

fn root(w: &World) -> PathBuf {
    w.dir.path().join("eval")
}

fn trial_dir(w: &World) -> PathBuf {
    root(w).join(MEMBER).join("runs/baseline-1")
}

fn run_entry(status: Option<Status>) -> RunEntry {
    RunEntry {
        label: "baseline".into(),
        index: 1,
        dir: "runs/baseline-1".into(),
        nonce: "nonce".into(),
        observed: None,
        started_at: "2026-10-20T00:00:01.000Z".into(),
        finished_at: status.map(|_| "2026-10-20T00:01:00.000Z".into()),
        status,
    }
}

fn manifest(status: Option<Status>) -> Manifest {
    Manifest {
        thread_id: "thread-1".into(),
        source_db: PathBuf::from("/db"),
        start: StartSummary {
            project_root: PathBuf::from("/p"),
            repository: PathBuf::from("/p"),
            repo_prefix: String::new(),
            head_commit: "abc".into(),
            head_ref: None,
            diff_bytes: 0,
            untracked_entries: 0,
            captured_at_ns: 1,
        },
        original_turns: Vec::new(),
        problem: None,
        sample: None,
        verify: None,
        candidate_overlay: None,
        swapped_roles: Vec::new(),
        common_overlay: None,
        changes: Default::default(),
        pins: None,
        configurations: vec!["baseline".into()],
        repeat: 1,
        simulator: BindingSummary {
            source: "agents.worker".into(),
            binding: RoleBindingConfig::default(),
        },
        budget: EvalBudgetConfig::default(),
        started_at: "2026-10-20T00:00:00.000Z".into(),
        finished_at: None,
        runs: vec![run_entry(status)],
    }
}

/// A group of one member whose only trial is `baseline-1`. `notice` is what the group's record
/// says of its completion notice.
fn seed(w: &World, group: &str, status: Option<Status>, notice: Option<&str>) {
    let root = root(w);
    let group_dir = root.join(".groups").join(group);
    std::fs::create_dir_all(&group_dir).unwrap();
    std::fs::write(group_dir.join("candidate.toml"), "[agents.worker]\n").unwrap();
    let member_dir = root.join(MEMBER);
    std::fs::create_dir_all(member_dir.join("runs/baseline-1")).unwrap();
    output::write_json(&member_dir.join(output::MANIFEST_FILE), &manifest(status)).unwrap();
    std::fs::write(
        group_dir.join("group.json"),
        serde_json::to_vec(&json!({
            "schema": 1,
            "id": group,
            "run_id": "run-7",
            "started_at": "2026-10-20T00:00:00.000Z",
            "candidate": group_dir.join("candidate.toml"),
            "members": [{
                "thread_id": "thread-1", "purpose": "target", "repeat": 1,
                "dir": member_dir, "pid": null,
                "stdout": group_dir.join("0.stdout.log"),
                "stderr": group_dir.join("0.stderr.log"),
                "exit": null,
            }],
            "finished_at": notice.map(|_| "2026-10-20T00:02:00.000Z"),
            "notice": notice,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// The replay's database writer; it flushes only when told, so what a reader sees was committed
/// by `append`.
fn writer(trial: &Path) -> Storage {
    Storage::open(StorageConfig {
        db_path: trial.join(output::DATABASE_FILE),
        flush_interval: Duration::from_secs(3600),
        checkpoint_interval: Duration::from_secs(3600),
        ..StorageConfig::default()
    })
    .unwrap()
}

fn append(storage: &Storage, events: &[Event]) {
    let handle = storage.handle();
    for event in events {
        handle.append_event(Some("eval"), event).unwrap();
    }
    handle.barrier().unwrap();
}

fn started() -> Event {
    Event::new(LifecycleEvent::AgentRunStarted {
        run_id: "root".into(),
        parent_run_id: None,
        agent_name: "agent".into(),
        role: "worker".into(),
    })
}

fn prompt(text: &str) -> Event {
    Event::new(LifecycleEvent::TaskPromptPublished {
        run_id: "root".into(),
        parent_run_id: None,
        agent_name: "agent".into(),
        role: "worker".into(),
        prompt: text.into(),
        user_text: None,
        skills: Vec::new(),
    })
}

fn message(text: &str) -> Event {
    Event::new(MessageEvent::MessageCompleted {
        run_id: "root".into(),
        text: text.into(),
    })
}

fn request(id: &str, purpose: &str, tokens: u64) -> storage::usage::UsageRequestRecord {
    storage::usage::UsageRequestRecord {
        context_tokens: None,
        usage_reported: true,
        request_id: id.into(),
        at_ns: 1,
        provider: "main".into(),
        profile: Some("main".into()),
        model: "gpt-test".into(),
        run_id: Some("root".into()),
        parent_run_id: None,
        role: Some("worker".into()),
        purpose: Some(purpose.into()),
        status: storage::usage::UsageStatus::Ok,
        failure: None,
        finish_reason: Some("stop".into()),
        input_tokens: tokens,
        output_tokens: 0,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        ttft_ms: None,
        generation: None,
        duration_ms: 1,
        cost_usd: Some(0.0),
        service_tier: None,
    }
}

static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn fresh(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    )
}

fn member_id() -> EvaluationMemberId {
    EvaluationMemberId::new(MEMBER).unwrap()
}

fn trial_ref() -> EvaluationTrialRef {
    EvaluationTrialRef {
        label: "baseline".into(),
        index: 1,
    }
}

fn trials(w: &World, group: &str) -> Result<ReadOutcome<EvaluationMemberTrials>, WorkbenchError> {
    let id = fresh("trials");
    let ask = || match w.query(Query::Evaluation(EvaluationQuery::ListEvaluationTrials(
        ListEvaluationTrials {
            operation_id: operation(&id),
            group: EvaluationGroupId::new(group).unwrap(),
            member: member_id(),
        },
    )))? {
        QueryReply::Evaluation(EvaluationReply::Trials(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    };
    ask()?;
    w.settle();
    ask()
}

fn trial(w: &World, group: &str) -> Result<ReadOutcome<EvaluationTrialSummary>, WorkbenchError> {
    let id = fresh("trial");
    let ask = || match w.query(Query::Evaluation(EvaluationQuery::GetEvaluationTrial(
        GetEvaluationTrial {
            operation_id: operation(&id),
            group: EvaluationGroupId::new(group).unwrap(),
            member: member_id(),
            trial: trial_ref(),
        },
    )))? {
        QueryReply::Evaluation(EvaluationReply::Trial(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    };
    ask()?;
    w.settle();
    ask()
}

fn transcript(
    w: &World,
    group: &str,
    after: Option<&EvaluationTranscriptCursor>,
) -> Result<ReadOutcome<EvaluationTranscriptPage>, WorkbenchError> {
    let id = fresh("transcript");
    let ask = || match w.query(Query::Evaluation(EvaluationQuery::GetEvaluationTranscript(
        GetEvaluationTranscript {
            operation_id: operation(&id),
            group: EvaluationGroupId::new(group).unwrap(),
            member: member_id(),
            trial: trial_ref(),
            after: after.cloned(),
        },
    )))? {
        QueryReply::Evaluation(EvaluationReply::Transcript(outcome)) => Ok(*outcome),
        other => panic!("{other:?}"),
    };
    ask()?;
    w.settle();
    ask()
}

fn texts(page: &EvaluationTranscriptPage) -> Vec<(EvaluationTranscriptKind, String)> {
    page.entries
        .iter()
        .map(|entry| (entry.kind, entry.text.clone()))
        .collect()
}

#[test]
fn a_running_trial_shows_its_tokens_and_follows_its_conversation_while_its_writer_works() {
    // Given: a launched group whose trial runs and whose writer has written a prompt, a reply and
    // the requests of the agent and of the user simulator.
    let monitor = LaunchMonitor::default();
    let w = evaluation_world(Some(monitor.clone()));
    seed(&w, GROUP, None, None);
    let _launched = monitor.launch_for_test(GROUP, &[root(&w).join(MEMBER)]);
    let storage = writer(&trial_dir(&w));
    append(
        &storage,
        &[started(), prompt("Fix the bug"), message("Looking")],
    );
    storage
        .handle()
        .record_usage_requests(vec![
            request("a", "agent_turn", 100),
            request("s", "user_simulation", 5_000),
        ])
        .unwrap();
    storage.handle().barrier().unwrap();

    // When: the cards are read.
    let list = trials(&w, GROUP).unwrap();

    // Then: the trial runs and its card counts the agent's tokens only.
    assert!(ready(&list.operation.state));
    let card = &list.data.unwrap().trials[0];
    assert_eq!(card.state, EvaluationTrialState::Running);
    assert_eq!(card.tokens, Some(100));
    assert!(card.problems.is_empty(), "{:?}", card.problems);

    // When: its conversation is read, the writer still being there.
    let first = transcript(&w, GROUP, None).unwrap().data.unwrap();

    // Then: the rows are there, and a row written afterwards is the only one the next page holds.
    assert_eq!(first.presence, ArtifactPresence::Present);
    assert_eq!(
        texts(&first),
        [
            (EvaluationTranscriptKind::User, "Fix the bug".to_owned()),
            (EvaluationTranscriptKind::Assistant, "Looking".to_owned()),
        ]
    );
    assert!(!first.more);
    append(&storage, &[message("Done")]);
    let second = transcript(&w, GROUP, Some(&first.next))
        .unwrap()
        .data
        .unwrap();
    assert_eq!(
        texts(&second),
        [(EvaluationTranscriptKind::Assistant, "Done".to_owned())]
    );

    // And: a request committed later shows on the next read of the cards.
    storage
        .handle()
        .record_usage_requests(vec![request("b", "agent_turn", 20)])
        .unwrap();
    storage.handle().barrier().unwrap();
    let list = trials(&w, GROUP).unwrap().data.unwrap();
    assert_eq!(list.trials[0].tokens, Some(120));
}

#[test]
fn a_trial_that_is_verifying_is_read_whether_the_screen_is_new_or_following() {
    // Given: a launched group whose replay closed its database and now runs verify: the outcome is
    // not written, the writer's side files are gone, and the run says so with its marker.
    let monitor = LaunchMonitor::default();
    let w = evaluation_world(Some(monitor.clone()));
    seed(&w, GROUP, None, None);
    let _launched = monitor.launch_for_test(GROUP, &[root(&w).join(MEMBER)]);
    let followed;
    let trial = trial_dir(&w);
    {
        let storage = writer(&trial);
        append(
            &storage,
            &[started(), prompt("Fix the bug"), message("Done")],
        );
        storage
            .handle()
            .record_usage_requests(vec![request("a", "agent_turn", 100)])
            .unwrap();
        storage.handle().barrier().unwrap();
        // A screen that follows the trial has read while the writer was there.
        let page = transcript(&w, GROUP, None).unwrap().data.unwrap();
        assert_eq!(page.entries.len(), 2);
        followed = page.next;
        drop(storage);
    }
    assert!(!trial.join("evorch.db-wal").exists());
    std::fs::write(trial.join(output::DATABASE_CLOSED_FILE), "").unwrap();
    assert!(!trial.join(output::OUTCOME_FILE).exists());

    // When: a screen opened now reads the conversation and the tokens, and so does one that follows.
    let fresh_screen = transcript(&w, GROUP, None).unwrap().data.unwrap();
    let list = trials(&w, GROUP).unwrap().data.unwrap();

    // Then: both are readable, and nothing was created next to the database.
    assert_eq!(fresh_screen.presence, ArtifactPresence::Present);
    assert_eq!(fresh_screen.entries.len(), 2);
    // And: the screen that followed goes on from its own cursor, which is still valid and has nothing new.
    let following = transcript(&w, GROUP, Some(&followed))
        .unwrap()
        .data
        .unwrap();
    assert_eq!(following.presence, ArtifactPresence::Present);
    assert!(following.entries.is_empty() && !following.more);
    assert_eq!(following.next, followed);
    assert_eq!(list.trials[0].state, EvaluationTrialState::Running);
    assert_eq!(list.trials[0].tokens, Some(100));
    assert!(list.trials[0].problems.is_empty());
    assert!(!trial.join("evorch.db-wal").exists());
    assert!(!trial.join("evorch.db-shm").exists());
}

#[test]
fn a_trial_nobody_is_known_to_run_is_not_read_through_a_database_that_may_have_a_writer() {
    // Given: a host that did not launch the group (it restarted) and a database with no side files.
    let w = evaluation_world(None);
    seed(&w, GROUP, None, None);
    let trial = trial_dir(&w);
    {
        let storage = writer(&trial);
        append(&storage, &[prompt("Fix the bug")]);
        drop(storage);
    }

    // When: the conversation is read.
    let page = transcript(&w, GROUP, None).unwrap().data.unwrap();

    // Then: it is not readable yet (missing, not a problem), the cursor stays at the start and
    // nothing was created.
    assert_eq!(page.presence, ArtifactPresence::Missing);
    assert!(page.entries.is_empty());
    assert!(!page.more);
    assert_eq!(page.next.as_str(), "v1:0:0:_");
    assert!(!trial.join("evorch.db-wal").exists());
    let list = trials(&w, GROUP).unwrap().data.unwrap();
    assert_eq!(list.trials[0].state, EvaluationTrialState::Unverified);
    assert_eq!(list.trials[0].tokens, None);
}

#[test]
fn a_finished_trial_is_summarised_with_its_outcome_and_the_files_it_changed() {
    // Given: a finished trial with an outcome, a diff that changes text, adds a binary file and
    // renames a file with a space, and no report.
    let w = evaluation_world(None);
    seed(&w, GROUP, Some(Status::Completed), None);
    let trial_path = trial_dir(&w);
    output::write_json(
        &trial_path.join(output::OUTCOME_FILE),
        &Outcome {
            status: Status::Completed,
            reason: "done".into(),
            user_turns: 2,
            tokens: 321,
            tool_calls: 3,
            elapsed_ms: 1_000,
            denied_requests: Vec::new(),
            pushed_refs: Vec::new(),
            verification: None,
        },
    )
    .unwrap();
    std::fs::write(
        trial_path.join(output::DIFF_FILE),
        "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,2 @@\n a\n+b\n\
diff --git a/logo.png b/logo.png\nnew file mode 100644\nBinary files /dev/null and b/logo.png differ\n\
diff --git a/old name.txt b/new name.txt\nsimilarity index 100%\nrename from old name.txt\nrename to new name.txt\n",
    )
    .unwrap();

    // When
    let summary = trial(&w, GROUP).unwrap().data.unwrap();
    let list = trials(&w, GROUP).unwrap().data.unwrap();

    // Then: the outcome, the files and their counts are told, and the card carries the outcome's tokens.
    assert_eq!(summary.outcome, ArtifactPresence::Present);
    assert_eq!(summary.result.unwrap().line.tokens, 321);
    assert_eq!(summary.diff, ArtifactPresence::Present);
    let files: Vec<_> = summary
        .changed_files
        .iter()
        .map(|file| (file.path.as_str(), file.added, file.removed, file.binary))
        .collect();
    assert_eq!(
        files,
        [
            ("src/lib.rs", Some(1), Some(0), false),
            ("logo.png", None, None, true),
            ("new name.txt", Some(0), Some(0), false),
        ]
    );
    assert!(summary.changed_files_complete);
    assert_eq!(summary.report, ArtifactPresence::Missing);
    assert_eq!(list.trials[0].tokens, Some(321));
}

#[test]
fn an_unknown_member_or_trial_is_not_found_and_a_foreign_cursor_is_refused() {
    let w = evaluation_world(None);
    seed(&w, GROUP, None, None);

    // When / Then: a group that is not there.
    let outcome = trials(&w, "20200101-000000-zzzzzz").unwrap();
    assert_eq!(
        outcome.operation.state,
        OperationState::Failed {
            code: ErrorCode::NotFound
        }
    );
    assert!(outcome.data.is_none());

    // And: a cursor this core did not write is invalid, not an empty page.
    let foreign = EvaluationTranscriptCursor::new("v9:1:2:_").unwrap();
    let error = transcript(&w, GROUP, Some(&foreign)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

fn group_notice(w: &World, group: &str) -> (Option<EvaluationGroupNotice>, bool) {
    let id = fresh("group");
    let ask = || match w
        .query(Query::Evaluation(EvaluationQuery::GetEvaluation(
            GetEvaluation {
                operation_id: operation(&id),
                group: EvaluationGroupId::new(group).unwrap(),
            },
        )))
        .unwrap()
    {
        QueryReply::Evaluation(EvaluationReply::Group(outcome)) => *outcome,
        other => panic!("{other:?}"),
    };
    ask();
    w.settle();
    let detail = ask().data.unwrap();
    (detail.notice, detail.notice_pending)
}

#[test]
fn a_notice_names_a_thread_that_is_found_not_recorded_or_could_not_be_looked_up() {
    // Given: the run the notice reached has a thread in the event database, another has none.
    let w = evaluation_world(None);
    w.store
        .handle()
        .upsert_run_context(&storage::RunContextRecord {
            run_id: "run-known".into(),
            role: "worker".into(),
            name: "chat:Worker:t".into(),
            parent_run_id: None,
            config_json: r#"{"thread_id":"thread-known"}"#.into(),
            messages_json: "[]".into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Running".into(),
            restorable: true,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        })
        .unwrap();
    w.store.handle().barrier().unwrap();
    let case = |group: &str, notice: &str| {
        seed(&w, group, Some(Status::Completed), Some(notice));
        group_notice(&w, group)
    };

    // When / Then: found.
    let (notice, pending) = case("20261020-000001-aaaaaa", "notice delivered to run-known");
    assert!(!pending);
    assert_eq!(
        notice,
        Some(EvaluationGroupNotice::Delivered {
            run: "run-known".into(),
            thread: EvaluationNoticeThread::Found {
                thread: workbench_protocol::ids::ThreadId::new("thread-known").unwrap()
            },
        })
    );

    // And: the lookup worked and the run has no row.
    let (notice, _) = case("20261020-000002-bbbbbb", "notice delivered to run-gone");
    assert_eq!(
        notice,
        Some(EvaluationGroupNotice::Delivered {
            run: "run-gone".into(),
            thread: EvaluationNoticeThread::NotRecorded,
        })
    );

    // And: the other sentences, and a record that is none of them.
    let (notice, _) = case(
        "20261020-000003-cccccc",
        "notice not delivered (evaluation host stopped; notice retained in report); eval_report shows the result",
    );
    assert_eq!(notice, Some(EvaluationGroupNotice::HostStopped));
    let (notice, _) = case(
        "20261020-000004-dddddd",
        "notice not delivered (run ended); eval_report shows the result",
    );
    assert_eq!(
        notice,
        Some(EvaluationGroupNotice::NotDelivered {
            reason: "run ended".into()
        })
    );
    let (notice, _) = case("20261020-000005-eeeeee", "something else");
    assert_eq!(
        notice,
        Some(EvaluationGroupNotice::Unrecognized {
            text: "something else".into()
        })
    );
}

#[test]
fn a_notice_whose_thread_lookup_cannot_run_is_unavailable_and_not_a_missing_record() {
    // Given: an area with no event database to look in.
    let w = world(|parts| Areas {
        evaluation: EvaluationArea::from_parts(
            parts.tasks,
            parts.projection.source("evaluation").unwrap(),
            parts.dir.join("eval"),
        ),
        ..Default::default()
    });
    seed(
        &w,
        GROUP,
        Some(Status::Completed),
        Some("notice delivered to run-known"),
    );

    // When
    let (notice, _) = group_notice(&w, GROUP);

    // Then: the lookup could not be made, which is not the same as the thread being unrecorded.
    assert_eq!(
        notice,
        Some(EvaluationGroupNotice::Delivered {
            run: "run-known".into(),
            thread: EvaluationNoticeThread::Unavailable,
        })
    );
}

#[test]
fn a_launched_group_whose_notice_is_still_to_come_is_pending_until_the_notice_is_recorded() {
    // Given: a launched group whose member ended and whose notice is not dealt with yet.
    let monitor = LaunchMonitor::default();
    let w = evaluation_world(Some(monitor.clone()));
    seed(&w, GROUP, Some(Status::Completed), None);
    let launched = monitor.launch_for_test(GROUP, &[root(&w).join(MEMBER)]);
    launched.exit(0, 0);

    // When / Then: the group is finished from its member, and the pending notice says what is missing.
    let (notice, pending) = group_notice(&w, GROUP);
    assert_eq!(notice, None);
    assert!(pending);

    // And: a core that did not launch the group has nothing pending.
    let restarted = evaluation_world(None);
    seed(&restarted, GROUP, Some(Status::Completed), None);
    let (notice, pending) = group_notice(&restarted, GROUP);
    assert_eq!(notice, None);
    assert!(!pending);
}
