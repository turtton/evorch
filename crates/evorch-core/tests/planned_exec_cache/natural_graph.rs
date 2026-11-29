use super::*;
use evorch_core::restart::{
    PreparationFailure, PreparationPolicy, PreparationStage, RestartCoordinator, RestartPhase,
};
use runtime::checkpoint::CheckpointBoundary;
use runtime::quiesce::{ResumeIntent, RunRecoveryRecord};

const ENV: &str = "EVORCH_TEST_CACHE_NATURAL_GRAPH";
const DELEGATE: &str = "original-delegate";

pub(super) fn selected() -> bool {
    std::env::var_os(ENV).is_some_and(|v| v == "1")
}

pub(super) fn configure(command: &mut OsCommand, graph: bool) -> &mut OsCommand {
    command.env(ENV, if graph { "1" } else { "0" })
}

pub(super) fn scripts(root: &Path) -> (Vec<ScriptedResponse>, force::Release) {
    let (shell, parent_answer, release) = force::scripts(root, false);
    let delegate = ScriptedResponse::tool_call("delegate-child", "mock-model", 0, DELEGATE, "delegate", [json!({"target":{"role":"worker"}, "prompt":"Run the shell fixture once and report its result"}).to_string()]);
    (
        vec![
            delegate,
            shell,
            ScriptedResponse::text_stream(
                "child-finish",
                "mock-model",
                ["child finished normally"],
            ),
            parent_answer,
            ScriptedResponse::text_stream(
                "child-delivered",
                "mock-model",
                ["child outcome received"],
            ),
        ],
        release,
    )
}

pub(super) async fn let_natural_attempt_expire(
    core: &RestartCoordinator,
    child: runtime::RunId,
    recipes: std::collections::BTreeMap<runtime::RunId, runtime::quiesce::RecoveryRecipe>,
) {
    let _clock = force::pause_for_predecessor();
    let id = core
        .request_planned_with_policy(
            recipes,
            PreparationPolicy {
                interrupt_on_timeout: false,
                ..force::policy()
            },
        )
        .unwrap();
    force::elapse_natural_wait(core).await;
    assert!(core.wait_sealed(id).await.is_err());
    let mut changes = core.subscribe();
    while core.snapshot().phase != RestartPhase::Running {
        changes.changed().await.unwrap();
    }
    let diagnostic = core
        .preparation_diagnostic(id)
        .expect("expired attempt remains inspectable after reopening");
    assert_eq!(diagnostic.reason, PreparationFailure::Deadline);
    assert!(diagnostic.retryable);
    assert!(diagnostic.causes.iter().any(|cause| cause.run == child));
    tokio::time::resume();
}

pub(super) async fn hold_shell_to_safe_point(
    root: &Path,
    core: &RestartCoordinator,
    child: runtime::RunId,
) {
    let mut changes = core.subscribe();
    while core.current_preparation_stage() != PreparationStage::SafePoints {
        changes.changed().await.unwrap();
    }
    assert_eq!(core.snapshot().phase, RestartPhase::WaitingSafePoint);
    assert!(
        core.snapshot()
            .blockers
            .iter()
            .any(|blocker| blocker.run == child)
    );
    force::release_shell(root).await;
}

pub(super) fn assert_checkpoints(
    runtime: &runtime::AgentRuntime,
    parent: &ResumeIntent,
    child: runtime::RunId,
) {
    assert_eq!(
        parent.checkpoint.as_ref().unwrap().boundary,
        CheckpointBoundary::ToolsWaiting
    );
    let child_intent = runtime
        .resume_intents()
        .unwrap()
        .into_iter()
        .find(|intent| intent.run_id == child)
        .unwrap();
    assert_eq!(child_intent.parent_run_id, Some(parent.run_id));
    assert!(child_intent.tool_intent.is_empty());
    assert_eq!(
        child_intent.checkpoint.unwrap().boundary,
        CheckpointBoundary::ToolsApplied
    );
}

fn results<'a>(request: &'a Value, call_id: &'a str) -> Vec<&'a Value> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .collect()
}

pub(super) fn assert_graph(
    db: &storage::Database,
    tx: &storage::recovery::restart::RestartTransaction,
    requests: &[Value],
    before: &Value,
    root: &Path,
) {
    let parent = before["run"].as_str().unwrap();
    let child = before["child"].as_str().unwrap();
    assert_eq!(tx.expected.len(), 2);
    let member = tx
        .expected
        .iter()
        .find(|member| member.run_id == child)
        .unwrap();
    assert_eq!(member.root_run_id, parent);
    let (evidence, consumed) = db
        .restart_tools_evidence("exec-cache", child, &member.incarnation)
        .unwrap()
        .unwrap();
    assert!(!evidence.boundary && !consumed);
    let record: RunRecoveryRecord = db
        .recovery_manifests()
        .unwrap()
        .into_iter()
        .filter_map(|loaded| loaded.record.ok())
        .flat_map(|record| record.members)
        .find_map(|member| {
            let record: RunRecoveryRecord = serde_json::from_str(&member.record_json).unwrap();
            (record.run_id.to_string() == parent).then_some(record)
        })
        .expect("captured parent's durable wait");
    let [wait] = &record.waits[..] else {
        panic!("one durable wait: {:?}", record.waits)
    };
    assert_eq!(wait.tool_call_id, DELEGATE);
    assert_eq!(wait.targets.len(), 1);
    assert_eq!(wait.targets[0].to_string(), child);

    let [
        parent_before,
        child_before,
        child_after,
        parent_after,
        delivery,
        next,
    ] = requests
    else {
        panic!("one request per turn: {}", requests.len())
    };
    for (previous, next) in [
        (child_before, child_after),
        (parent_before, parent_after),
        (parent_after, delivery),
        (delivery, next),
    ] {
        assert_append_only(CacheProtocol::OpenAi, previous, next).unwrap();
    }
    assert!(results(child_before, force::CALL).is_empty());
    let child_result = results(child_after, force::CALL);
    assert_eq!(child_result.len(), 1);
    assert!(
        child_result[0]["content"]
            .as_str()
            .unwrap()
            .contains("shell finished normally")
    );
    assert!(results(parent_before, DELEGATE).is_empty());
    let parent_result = results(parent_after, DELEGATE);
    assert_eq!(parent_result.len(), 1);
    assert_eq!(parent_result[0]["content"], "Done");
    let delivered = |request: &Value| {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user"
                    && message["content"].as_str().is_some_and(|text| {
                        text.contains(&format!("from={child}"))
                            && text.contains("child finished normally")
                    })
            })
            .count()
    };
    assert_eq!(delivered(delivery), 1);
    assert_eq!(delivered(next), 1);
    assert_eq!(results(next, DELEGATE), parent_result);
    force::assert_effect_once(root);

    let usage: Vec<(u64, u64)> = serde_json::from_value(before["usage"].clone()).unwrap();
    let conn = rusqlite::Connection::open(root.join("config/evorch-events.db")).unwrap();
    let mut statement = conn.prepare("SELECT input_tokens, cache_read_tokens FROM usage_requests WHERE run_id=?1 AND rowid>?2 ORDER BY at_ns, rowid").unwrap();
    let mut cached = |id: &str| {
        statement
            .query_map(
                rusqlite::params![id, before["usage_watermark"].as_i64().unwrap()],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let parent_usage = cached(parent);
    let child_usage = cached(child);
    assert!(usage[0].0 > 0 && usage[1].0 > 0);
    assert_eq!(parent_usage.len(), 3);
    assert_eq!(child_usage.len(), 1);
    assert_eq!(parent_usage[0].1, usage[0].0);
    assert_eq!(child_usage[0].1, usage[1].0);
    assert_eq!(parent_usage[1].1, parent_usage[0].0);
    assert_eq!(parent_usage[2].1, parent_usage[1].0);
}
