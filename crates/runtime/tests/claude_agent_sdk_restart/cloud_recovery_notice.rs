//! A cloud chat stopped with a call still in its environment, continued by its user (ADR 0056
//! §10): the host's new session is told of the interrupted call once, within the one summary the
//! continuation already makes, with the same catalog and no call sent again.

use super::*;
use claude_agent_sdk_support::finished_continuation::{Start, assert_continued};
use runtime::StopScope;
use runtime::cloud_exec::testing::{self, FixedResolver, ScriptedDispatch, Stop};

const NOTICE_HEADER: &str = "[Runtime notice: CloudToolRecovery]";
/// The ID the mock gives the first call of the second request: the chat answers once before the
/// interrupted turn, so that the new session is given that turn's input as a quote.
const CALL: &str = "toolu_mock2a";

fn occurrences(texts: &[String], needle: &str) -> usize {
    texts.iter().map(|text| text.matches(needle).count()).sum()
}

fn notice_receipts(database: &std::path::Path) -> u64 {
    rusqlite::Connection::open(database)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM host_input_receipts WHERE status = 'delivered' \
             AND json_extract(provenance_json, '$.kind') = 'cloud_recovery_notice'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

// Given: a cloud chat served by the SDK backend whose `read` was sent to the environment, and
//        which was stopped before the result came back
// When: its user sends a message, and then another turn follows
// Then: the host's one summary of the finished run starts a new session that is told of the
//       interrupted call once, as a host notice and not as something the user said; the catalog
//       and the recorded call stay, the next turn reuses that input, and nothing is sent to the
//       environment again
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_cloud_chat_is_told_of_its_interrupted_call_once_in_the_new_session() {
    let rig = Rig::start_observing_mcp().await.with_storage();
    let dispatch = ScriptedDispatch::new(|_| ScriptedDispatch::completed("remote body"));
    dispatch.stop_at(CALL, Stop::AfterSend);
    assert!(testing::install(
        &rig.runtime,
        FixedResolver::Cloud,
        dispatch.clone()
    ));
    let mut events = rig.bus.subscribe();
    let run = rig.chat("sdk-cloud-recovery", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime
        .send_message(run, format!(r#"go [call-tool:{READ}:{{"path":"a.txt"}}]"#))
        .unwrap();
    dispatch.stopped().await;
    assert_eq!(dispatch.sent().len(), 1);
    rig.runtime.stop(run, StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
    sdk::wait_retired().await;

    let mut events = rig.bus.subscribe();
    let start = Start::of(&rig, run);
    rig.runtime
        .continue_goal(run, "carry on".into(), run_config())
        .expect("the stopped chat is continued");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    // The boundary, the catalog, the call's record and the next turn's reuse of the input. The
    // interrupted turn was never completed, so its input is marked as a possible duplicate.
    let texts = assert_continued(&rig, &rig.runtime, &mut events, run, &start, true).await;

    assert_eq!(occurrences(&texts, NOTICE_HEADER), 1, "{texts:#?}");
    // One input: the quoted earlier input, then the generic notice, then this one as a line of
    // the host's own (not a quote), and the message last.
    let input = texts.join("\n");
    let at = |needle: &str| {
        input
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is not in {input}"))
    };
    let quoted = at("\n> go [call-tool:");
    let generic = at("\n[Runtime tool error: ToolExecutionOutcomeUnknown]");
    let cloud = at(&format!("\n{NOTICE_HEADER}\nTool call {CALL} "));
    assert!(quoted < generic && generic < cloud, "{input}");
    assert!(input.ends_with("\ncarry on"), "{input}");
    assert_eq!(dispatch.attempts().len(), 1, "the call is not sent again");
    assert!(rig.executed.calls().is_empty(), "nor run on this machine");
    assert_eq!(
        notice_receipts(&rig.dir.path().join("sdk-e2e.db")),
        1,
        "the notice is adopted once"
    );
}
