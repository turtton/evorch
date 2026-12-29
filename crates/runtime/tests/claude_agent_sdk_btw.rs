#![cfg(target_os = "linux")]
//! Side questions (`/btw`) answered by a fork of the run's session (ADR 0048 §1), on the pinned
//! bundle in the product sandbox against the loopback mock.
//!
//! A question forks the run's session at the last position the host and the SDK both confirmed:
//! it reads a copy of the confirmed bytes of the run's transcript copy, runs under a session ID
//! of its own, answers once and runs no tool. The run's own session, copy and record are not
//! touched, and the question uses one of the two auxiliary slots, never the run's.
mod claude_agent_sdk_support;
#[path = "../../providers/tests/claude_agent_sdk_bridge/profile.rs"]
mod profile;

use std::{collections::BTreeMap, os::fd::OwnedFd, path::Path, sync::Arc};

use claude_agent_sdk_support::continuity::{
    host_continuity_broken_with, host_messages, instruction_blocks,
};
use claude_agent_sdk_support::mock::{BYTES_PER_TOKEN, Recorded};
use claude_agent_sdk_support::*;
use config::types::AgentSdkLive;
use event_bus::AgentRunPhase;
use providers::provider::claude_agent_sdk::{self as sdk, LoopbackUpstream};
use runtime::btw::{BtwAnswer, BtwError};
use serde_json::{Value, json};

/// The counting tolerance of ADR 0048, in bytes.
const ALLOWED: usize = 32 * BYTES_PER_TOKEN;

/// The kernel retains create events even if a request removes its private area before finishing.
struct PrivateAreaWatch(OwnedFd);

impl PrivateAreaWatch {
    fn new(parent: &Path) -> Self {
        use rustix::fs::inotify;
        let fd = inotify::init(inotify::CreateFlags::NONBLOCK).unwrap();
        inotify::add_watch(&fd, parent, inotify::WatchFlags::CREATE).unwrap();
        Self(fd)
    }

    fn created(&self) -> Vec<String> {
        use rustix::fs::inotify::{self, ReadFlags};
        let mut buffer = [std::mem::MaybeUninit::uninit(); 4096];
        let mut reader = inotify::Reader::new(&self.0, &mut buffer);
        let mut names = Vec::new();
        loop {
            let event = match reader.next() {
                Err(rustix::io::Errno::WOULDBLOCK) => break,
                other => other.unwrap(),
            };
            if event.events().intersects(ReadFlags::CREATE) {
                names.push(
                    event
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                );
            }
        }
        names
    }
}

/// A long text every request shares, so that what a request adds is far over the tolerance.
fn opening(text: &str) -> String {
    format!("{text} {}", "A harmless shared paragraph. ".repeat(100))
}

struct Fx {
    rig: Rig,
    events: event_bus::EventReceiver,
    run: runtime::RunId,
    /// The launch of the run's own session, as the ledger names it.
    session: sandbox::ChildId,
    _keep: Option<tempfile::TempDir>,
}

impl Fx {
    /// A chat run whose first turn has ended.
    async fn start() -> Self {
        let rig = Rig::start().await.with_storage();
        Self::chat(rig, None).await
    }

    /// A chat run whose first turn asks for a tool of the host and has ended.
    async fn start_with_a_tool_call() -> Self {
        let rig = Rig::start().await.with_storage();
        let prompt = format!(
            r#"{} [call-tool:{READ}:{{"path":"a.txt"}}]"#,
            opening("first question")
        );
        Self::chat_with(rig, None, &prompt).await
    }

    async fn chat(rig: Rig, keep: Option<tempfile::TempDir>) -> Self {
        Self::chat_with(rig, keep, &opening("first question")).await
    }

    async fn chat_with(rig: Rig, keep: Option<tempfile::TempDir>, prompt: &str) -> Self {
        let mut events = rig.bus.subscribe();
        let run = rig.chat("sdk-btw", prompt);
        until_phase(&mut events, run, AgentRunPhase::Waiting).await;
        let launches = rig.ledger.children();
        let [session] = &launches[..] else {
            panic!("the run's session is the one launch that runs: {launches:?}");
        };
        Self {
            session: session.id,
            rig,
            events,
            run,
            _keep: keep,
        }
    }

    async fn turn(&mut self, text: &str) {
        self.rig
            .runtime
            .send_message(self.run, text.into())
            .unwrap();
        until_phase(&mut self.events, self.run, AgentRunPhase::Waiting).await;
    }

    async fn ask(&self, question: &str) -> Result<BtwAnswer, BtwError> {
        self.rig
            .runtime
            .btw_snapshot(self.run)
            .unwrap()
            .ask(question)
            .await
    }

    async fn end(mut self) {
        self.rig
            .runtime
            .stop(self.run, runtime::StopScope::SelfOnly)
            .unwrap();
        until_phase(&mut self.events, self.run, AgentRunPhase::Stopped).await;
        self.rig.settle().await;
    }

    /// The processes of the run's own session, held still. The CLI rewrites its config on its own
    /// after its turn has ended; while it is held, only the host or a fork can change the run's
    /// copy, and the run's processes stay the ones they were.
    fn hold_session(&self) -> tree::Held<'_> {
        let launches = self.rig.ledger.children();
        let leader = launches
            .iter()
            .find(|launch| launch.id == self.session)
            .and_then(|launch| launch.leader)
            .expect("the run's session runs");
        tree::Held::new(leader.try_into().unwrap())
    }

    /// Every file under the run's own copy directory, by path, with its bytes. Read only while
    /// the session that writes there is held.
    fn copy(&self, _held: &tree::Held<'_>) -> BTreeMap<String, Vec<u8>> {
        let dir = self.rig.copy_of(self.run).expect("the run holds a copy");
        let mut all = BTreeMap::new();
        let mut stack = vec![dir.clone()];
        while let Some(path) = stack.pop() {
            for entry in std::fs::read_dir(&path).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let name = path.strip_prefix(&dir).unwrap().display().to_string();
                    all.insert(name, std::fs::read(&path).unwrap());
                }
            }
        }
        all
    }

    /// The processes of the run's own session and the scratch directories of live sessions.
    fn trees(&self) -> usize {
        self.rig.children().len()
    }

    /// The model CLIs that are still running (the bridge of a fork stays until the host stops it): one
    /// that has exited and is not yet waited for is no longer one.
    fn running(&self) -> usize {
        self.rig
            .children()
            .iter()
            .filter(|process| process.comm == "claude")
            .filter(|process| {
                std::fs::read_to_string(format!("/proc/{}/stat", process.pid))
                    .ok()
                    .and_then(|stat| {
                        stat.rsplit_once(") ")
                            .map(|(_, rest)| rest.starts_with('Z'))
                    })
                    == Some(false)
            })
            .count()
    }

    fn scratch(&self) -> usize {
        self.rig.session_dirs().len()
    }

    fn id(&self) -> String {
        self.run.to_string()
    }
}

fn system_texts(request: &Recorded) -> Vec<String> {
    request.body["system"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .filter(|text| !text.starts_with("x-anthropic-billing-header"))
        .map(str::to_owned)
        .collect()
}

fn wire(request: &Recorded) -> String {
    request.body.to_string()
}

fn reused(previous: &Recorded, next: &Recorded) -> bool {
    next.cached_bytes + ALLOWED >= previous.prompt_bytes
}

// ---- AC-B1, AC-B4, AC-B5: a settled question ------------------------------------------------

// Given: a chat run whose first turn has ended
// When: a side question is asked of its settled snapshot, and then the run takes its next turn
// Then: the fork's wire carries the run's instructions and ordered tool catalog, the run's whole
//       conversation and the question after it, and no tool result; the run's own copy, record,
//       session and process are exactly as they were; the fork's process and scratch directory
//       are gone; and the run's next request keeps the earlier ones as a prefix and reads the
//       previous input from the cache
#[tokio::test(flavor = "multi_thread")]
async fn a_settled_question_is_answered_by_a_fork_and_leaves_the_run_alone() {
    let mut fx = Fx::start().await;
    let held = fx.hold_session();
    let before = (
        fx.copy(&held),
        fx.trees(),
        fx.scratch(),
        sdk::session_record_of(&fx.id()).unwrap(),
    );
    assert_ne!(before.3, sdk::SessionRecord::Absent);

    let answer = fx.ask("what was asked first?").await.expect("answered");
    assert!(answer.source.settled);
    assert!(!answer.text.trim().is_empty());
    sdk::wait_retired().await;

    assert_eq!(
        fx.copy(&held),
        before.0,
        "the run's copy and record changed"
    );
    assert_eq!(fx.trees(), before.1, "a process of the fork is left");
    assert_eq!(
        fx.scratch(),
        before.2,
        "a scratch directory of the fork is left"
    );
    assert_eq!(sdk::session_record_of(&fx.id()).unwrap(), before.3);
    assert_eq!(fx.rig.executed.count(), 0, "a tool was run");

    let all = fx.rig.mock.requests();
    assert_eq!(all.len(), 2, "the run's turn and the fork's one request");
    let (parent, fork) = (&all[0], &all[1]);
    // What the fork's wire shares with the run's.
    assert_eq!(fork.tools, parent.tools, "the run's ordered catalog");
    assert_eq!(system_texts(fork), system_texts(parent));
    assert_eq!(fork.body["tools"], parent.body["tools"]);
    assert_eq!(fork.model, parent.model);
    // The conversation: the run's first turn and the question; no tool result anywhere.
    let messages = host_messages(fork);
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(messages[0]["role"], "user");
    assert!(messages[0].to_string().contains("first question"));
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[2]["role"], "user");
    assert!(messages[2].to_string().contains("what was asked first?"));
    assert!(
        !messages
            .iter()
            .any(|m| m.to_string().contains("tool_result")),
        "a tool result in the fork's messages"
    );
    assert!(fork.tool_results.is_empty());

    // The run goes on: its next request continues its own first one.
    drop(held);
    fx.turn("second question").await;
    let all = fx.rig.mock.requests();
    assert_eq!(all.len(), 3);
    let next = &all[2];
    assert_eq!(
        host_continuity_broken_with(parent, next, &instruction_blocks(parent)),
        None
    );
    assert!(parent.prompt_bytes > 4 * ALLOWED);
    assert!(
        reused(parent, next),
        "the next turn reused {} of {} input bytes",
        next.cached_bytes,
        parent.prompt_bytes
    );
    assert!(
        !wire(next).contains("what was asked first?"),
        "the question is in the run's own conversation"
    );
    assert_eq!(fx.rig.executed.count(), 0);
    fx.end().await;
}

// ---- AC-B5, SDK verification: a conversation that holds a finished tool call ----------------

// Given: a chat run whose first turn called a tool of the host, got its result and ended
// When: a side question is asked, and then the run takes its next turn
// Then: the fork's wire carries the call and its result as the run sent them (the same call ID,
//       the same result content, in the same order) and nothing more: the tool is not run
//       again and no result is made up; and the run's next request keeps its earlier requests
//       as a prefix, carries that one result only and reads the previous input from the cache
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_of_a_conversation_with_a_finished_tool_call_carries_it_as_it_was() {
    let mut fx = Fx::start_with_a_tool_call().await;
    assert_eq!(fx.rig.executed.count(), 1, "the run's own tool call");
    let answer = fx.ask("what did the tool say?").await.expect("answered");
    assert!(answer.source.settled);
    sdk::wait_retired().await;

    let all = fx.rig.mock.requests();
    assert_eq!(all.len(), 3, "the run's two requests and the fork's one");
    let (step, fork) = (&all[1], &all[2]);
    assert_eq!(step.tool_results.len(), 1);
    assert!(step.tool_results[0].text.starts_with("contents of a.txt"));
    assert_eq!(fork.tool_results.len(), 1, "{:?}", fork.tool_results);
    assert_eq!(fork.tool_results[0].id, step.tool_results[0].id);
    // The content is the host's; the CLI adds its own reminder after it, which is its own.
    assert!(fork.tool_results[0].text.starts_with("contents of a.txt"));
    assert!(!fork.tool_results[0].is_error);
    // The calls of the conversation are the run's, by ID and by order.
    let call_ids = |request: &Recorded| {
        request.body["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .filter(|block| block["type"] == "tool_use")
            .map(|block| block["id"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(call_ids(fork), call_ids(step));
    assert_eq!(call_ids(fork).len(), 1);
    // What the run sent (user, the call, the result) comes first and unchanged; then the run's
    // answer and the question.
    let (run_side, fork_side) = (host_messages(step), host_messages(fork));
    assert_eq!(fork_side.len(), run_side.len() + 2, "{fork_side:?}");
    assert_eq!(fork_side[..run_side.len()], run_side[..]);
    assert_eq!(fork_side[run_side.len()]["role"], "assistant");
    assert!(
        fork_side
            .last()
            .unwrap()
            .to_string()
            .contains("what did the tool say?")
    );
    assert_eq!(fx.rig.executed.count(), 1, "the fork ran a tool again");

    fx.turn("second question").await;
    let all = fx.rig.mock.requests();
    assert_eq!(all.len(), 4);
    let next = &all[3];
    assert_eq!(
        host_continuity_broken_with(step, next, &instruction_blocks(step)),
        None
    );
    assert_eq!(next.tool_results.len(), 1, "{:?}", next.tool_results);
    assert_eq!(next.tool_results[0].id, step.tool_results[0].id);
    assert!(
        reused(step, next),
        "the next turn reused {} of {} input bytes",
        next.cached_bytes,
        step.prompt_bytes
    );
    assert_eq!(fx.rig.executed.count(), 1);
    fx.end().await;
}

// ---- AC-B2, M6: a tool request --------------------------------------------------------------

// Given: a fork whose model answers with a call of a tool of the run's catalog, or of one that
//        catalog does not have (which the CLI would reject by itself and then infer again)
// When: the question is asked
// Then: the question ends as a refused tool call, the host runs and dispatches nothing, the
//       fork's one request is still the only one after its tree is confirmed gone, and no process
//       or scratch directory of it is left
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_the_fork_asks_for_is_refused_and_is_neither_run_nor_followed_by_a_second_inference()
{
    for call in [
        r#"[call-tool:read:{"path":"a.txt"}]"#,
        r#"[call-tool:not_in_the_catalog:{"x":1}]"#,
    ] {
        let fx = Fx::start().await;
        let held = fx.hold_session();
        let before = (fx.copy(&held), fx.trees(), fx.scratch());
        let refused = fx.ask(&format!("look at this {call}")).await;
        assert_eq!(refused.unwrap_err(), BtwError::UnexpectedToolCall, "{call}");
        sdk::wait_retired().await;
        assert_eq!(
            fx.rig.mock.requests().len(),
            2,
            "{call}: a second inference"
        );
        assert_eq!(fx.rig.executed.count(), 0, "{call}: a tool was run");
        assert_eq!((fx.copy(&held), fx.trees(), fx.scratch()), before, "{call}");
        // Counted again once the tree is gone: nothing was sent after the kill either.
        assert_eq!(fx.rig.mock.requests().len(), 2, "{call}");
        drop(held);
        fx.end().await;
    }
}

// ---- M6: the bridge stops the fork itself ---------------------------------------------------

// Given: a fork that asked for a tool, whose host is held just there, so that the host cannot
//        kill anything (for a tool of the catalog, and for one the CLI would reject by itself)
// When: the fork's tree is looked at while the host is held
// Then: the tree ends on its own (the bridge killed the CLI and left), and no second inference
//       has reached the model; the host then refuses the call
#[tokio::test(flavor = "multi_thread")]
async fn the_bridge_stops_a_fork_that_asked_for_a_tool_before_it_can_infer_again() {
    for call in [
        r#"[call-tool:read:{"path":"a.txt"}]"#,
        r#"[call-tool:not_in_the_catalog:{"x":1}]"#,
    ] {
        let fx = Fx::start().await;
        let alone = fx.running();
        let hold = sdk::hold_fork_tool_requests_for_tests(true).unwrap();
        let snapshot = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
        let ask = format!("look at this {call}");
        let asked = tokio::spawn(async move { snapshot.ask(&ask).await });
        hold.reached().await;
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            while fx.running() > alone {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{call}: the fork's CLI did not end by itself"));
        assert_eq!(
            fx.rig.mock.requests().len(),
            2,
            "{call}: a second inference"
        );
        hold.release();
        assert_eq!(
            asked.await.unwrap().unwrap_err(),
            BtwError::UnexpectedToolCall,
            "{call}"
        );
        sdk::hold_fork_tool_requests_for_tests(false);
        sdk::wait_retired().await;
        assert_eq!(fx.rig.mock.requests().len(), 2, "{call}");
        fx.end().await;
    }
}

// ---- B0-1: what the question is about -------------------------------------------------------

// Given: a settled snapshot of the first turn, taken before the run's second turn ended
// When: it is asked after the run moved on
// Then: nothing starts (no request, no process, no scratch directory) and the error says the
//       conversation moved on; asked again from a fresh snapshot, it is answered
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_conversation_the_run_moved_on_from_starts_nothing() {
    let mut fx = Fx::start().await;
    let stale = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
    assert!(stale.source().settled);
    fx.turn("second question").await;
    let held = fx.hold_session();
    let before = (
        fx.rig.mock.requests().len(),
        fx.trees(),
        fx.scratch(),
        fx.copy(&held),
    );
    let refused = stale.ask("too late?").await.unwrap_err();
    assert!(
        matches!(&refused, BtwError::ProviderFailed(why) if why.contains("moved on")),
        "{refused:?}"
    );
    sdk::wait_retired().await;
    assert_eq!(
        (
            fx.rig.mock.requests().len(),
            fx.trees(),
            fx.scratch(),
            fx.copy(&held)
        ),
        before
    );
    drop(held);
    assert!(fx.ask("now?").await.unwrap().source.settled);
    fx.end().await;
}

// ---- B0-8: no confirmed position ------------------------------------------------------------

// Given: a run whose first turn is still being answered
// When: a question is asked
// Then: it is refused with an explicit error, and nothing starts
#[tokio::test(flavor = "multi_thread")]
async fn a_question_before_the_first_turn_has_ended_is_refused_and_starts_nothing() {
    let rig = Rig::start().await.with_storage();
    let mut events = rig.bus.subscribe();
    rig.mock.hold_response(1);
    let run = rig.chat("sdk-btw-early", "first question");
    rig.mock.wait_requests(1).await;
    let snapshot = rig.runtime.btw_snapshot(run).unwrap();
    assert!(!snapshot.source().settled);
    let refused = snapshot.ask("anything yet?").await.unwrap_err();
    assert!(
        matches!(&refused, BtwError::ProviderFailed(why) if why.contains("no confirmed position")),
        "{refused:?}"
    );
    assert_eq!(rig.mock.requests().len(), 1, "a fork started");
    rig.mock.release();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    rig.runtime.stop(run, runtime::StopScope::SelfOnly).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}

// ---- B0-2, B0-6: the run is busy ------------------------------------------------------------

// Given: a run whose second turn is held at the model while its copy grows past the confirmed
//        position of the first
// When: a question is asked of the (unsettled) snapshot, and the turn is let go
// Then: the question is answered from the first turn's position, with none of the second turn in
//       its wire, while the run's turn is still held; the confirmed bytes of the run's copy are
//       unchanged and the run's turn and the one after it go on normally
#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_while_the_run_is_busy_is_answered_from_its_last_confirmed_position() {
    let mut fx = Fx::start().await;
    let confirmed = fx.copy(&fx.hold_session());
    fx.rig.mock.hold_response(2);
    fx.rig
        .runtime
        .send_message(fx.run, "turn two marker-two".into())
        .unwrap();
    fx.rig.mock.wait_requests(2).await;

    let snapshot = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
    assert!(!snapshot.source().settled);
    let answer = snapshot.ask("what do you know?").await.expect("answered");
    assert!(!answer.source.settled);
    let all = fx.rig.mock.requests();
    assert_eq!(all.len(), 3, "the run's two turns and the fork");
    let fork = &all[2];
    let messages = host_messages(fork);
    assert_eq!(
        messages.len(),
        3,
        "the first turn and the question: {messages:?}"
    );
    assert!(!wire(fork).contains("marker-two"), "the turn in progress");

    // The confirmed bytes did not change while the run's turn was held and after the fork.
    let now = fx.copy(&fx.hold_session());
    for (name, bytes) in confirmed
        .iter()
        .filter(|(name, _)| name.ends_with(".jsonl"))
    {
        assert!(
            now[name].starts_with(bytes),
            "{name}: the confirmed bytes of the run's copy changed"
        );
    }
    fx.rig.mock.release();
    until_phase(&mut fx.events, fx.run, AgentRunPhase::Waiting).await;
    fx.turn("turn three").await;
    sdk::wait_retired().await;
    assert_eq!(fx.rig.mock.requests().len(), 4);
    fx.end().await;
}

// Given: a question held at the model
// When: a second question is asked
// Then: the second is answered while the first is still held, and the first then ends normally
#[tokio::test(flavor = "multi_thread")]
async fn two_questions_run_side_by_side() {
    let fx = Fx::start().await;
    fx.rig.mock.hold_response(2);
    let first = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
    let held = tokio::spawn(async move { first.ask("question A").await });
    fx.rig.mock.wait_requests(2).await;
    assert!(fx.ask("question B").await.is_ok(), "B waits for A");
    assert!(!held.is_finished(), "A was let go too soon");
    fx.rig.mock.release();
    assert!(held.await.unwrap().is_ok());
    sdk::wait_retired().await;
    fx.end().await;
}

// ---- B0-3: the run is deleted ---------------------------------------------------------------

// Given: a question held at the model
// When: the run's thread is deleted
// Then: the question ends with an error, no process, scratch directory or copy is left, and
//       nothing more reaches the upstream when the model is let go
#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_run_while_a_question_is_answered_leaves_nothing() {
    let fx = Fx::start().await;
    fx.rig.mock.hold_response(2);
    let snapshot = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
    let held = tokio::spawn(async move { snapshot.ask("held question").await });
    fx.rig.mock.wait_requests(2).await;
    sdk::forget_run(&fx.id());
    assert!(held.await.unwrap().is_err());
    sdk::wait_retired().await;
    fx.rig.mock.release();
    assert_eq!(fx.rig.mock.requests().len(), 2);
    assert!(fx.rig.children().is_empty(), "{:?}", fx.rig.children());
    assert!(fx.rig.session_dirs().is_empty());
    assert!(fx.rig.copy_dirs().is_empty());
}

// Given: both auxiliary slots held by questions that are held just before their processes are
//        spawned, and a third question waiting for a slot
// When: the run's thread is deleted
// Then: all three are withdrawn before any process exists: no request, no child, no copy
#[tokio::test(flavor = "multi_thread")]
async fn deleting_the_run_withdraws_questions_waiting_for_a_slot_and_for_a_spawn() {
    let fx = Fx::start().await;
    let seen = fx.rig.mock.seen_requests().len();
    let hold = sdk::hold_spawns_for_tests(true).unwrap();
    let mut asks = Vec::new();
    for index in 0..3 {
        let snapshot = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
        asks.push(tokio::spawn(async move {
            snapshot.ask(&format!("question {index}")).await
        }));
    }
    hold.reached().await;
    let mut waiting = sdk::auxiliary_waiting();
    waiting.wait_for(|waiting| *waiting >= 1).await.unwrap();

    sdk::forget_run(&fx.id());
    hold.release();
    for ask in asks {
        assert!(ask.await.unwrap().is_err());
    }
    sdk::wait_retired().await;
    sdk::hold_spawns_for_tests(false);
    assert_eq!(
        fx.rig.mock.requests().len(),
        1,
        "a question reached the model"
    );
    assert_eq!(
        fx.rig.mock.seen_requests().len(),
        seen,
        "a question's process reached the upstream"
    );
    assert!(fx.rig.children().is_empty(), "{:?}", fx.rig.children());
    assert!(fx.rig.session_dirs().is_empty());
    assert!(fx.rig.copy_dirs().is_empty());
}

// Given: both auxiliary slots held by questions that are held just before their processes are
//        spawned, a third question about the run's first turn waiting for a slot, and then the
//        run's second turn ends while it waits
// When: the held questions are let go and the third gets its slot
// Then: the third is refused for the position having moved on, and nothing of it exists: no copy,
//       no process, no request. The held ones, which were about the position they were judged
//       against, are answered
#[tokio::test(flavor = "multi_thread")]
async fn a_question_that_waited_for_a_slot_while_the_run_moved_on_starts_nothing() {
    let mut fx = Fx::start().await;
    let (dirs, copies) = (fx.rig.session_dirs().len(), fx.rig.copy_dirs().len());
    let private_area_watch =
        PrivateAreaWatch::new(&fx.rig.work_base.join(std::process::id().to_string()));
    let hold = sdk::hold_spawns_for_tests(true).unwrap();
    let mut held = Vec::new();
    for index in 0..2 {
        let snapshot = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
        held.push(tokio::spawn(async move {
            snapshot.ask(&format!("held question {index}")).await
        }));
        hold.reached().await;
    }
    let snapshot = fx.rig.runtime.btw_snapshot(fx.run).unwrap();
    let late = tokio::spawn(async move { snapshot.ask("late question").await });
    let mut waiting = sdk::auxiliary_waiting();
    waiting.wait_for(|waiting| *waiting >= 1).await.unwrap();

    fx.turn("second question").await;
    let before = fx.rig.mock.requests().len();
    assert_eq!(before, 2, "the run's two turns");
    let spawned_before_release = fx.rig.ledger.child_stats().registered;
    let held_count = held.len();
    let held_areas = private_area_watch.created();
    assert_eq!(
        held_areas.len(),
        held_count,
        "the held questions created private areas; observed {held_areas:?}"
    );
    hold.release();
    for ask in held {
        assert!(ask.await.unwrap().is_ok());
    }
    let refused = late.await.unwrap().unwrap_err();
    assert!(
        matches!(refused, BtwError::ProviderFailed(_)),
        "{refused:?}"
    );
    sdk::wait_retired().await;
    sdk::hold_spawns_for_tests(false);
    let late_areas = private_area_watch.created();
    assert!(
        late_areas.is_empty(),
        "the stale waiter created private areas: {late_areas:?}"
    );
    assert_eq!(
        fx.rig.ledger.child_stats().registered - spawned_before_release,
        held_count as u64,
        "each held question starts one process; the stale waiter adds zero"
    );
    assert_eq!(
        fx.rig.mock.requests().len(),
        before + 2,
        "only the two held questions reached the model"
    );
    assert_eq!(
        fx.rig.session_dirs().len(),
        dirs,
        "a directory of a question is left"
    );
    assert_eq!(
        fx.rig.copy_dirs().len(),
        copies,
        "a copy of a question is left"
    );
    fx.end().await;
}

// ---- B0-4: the account (S3) -----------------------------------------------------------------

// Given: a run on a dedicated profile whose account the service now reports as another one
// When: a question is asked
// Then: the launch is refused before the fork is given anything: no further request reaches the
//       Messages endpoint, and the run is untouched
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_under_another_account_is_refused_before_it_is_sent_anything() {
    sdk::open_bundles_outside_the_store_for_tests(false);
    let root = profile::private_dir();
    let dedicated = profile::Profile::create(root.path(), "max", false);
    let (store, expected) = (
        dedicated.dir.clone(),
        dedicated.account().as_str().to_owned(),
    );
    let rig = Rig::start_configured(|config| {
        let entry = config.providers.get_mut(PROFILE).unwrap();
        entry.backend = None;
        entry.sdk_live = Some(AgentSdkLive {
            bundle: bundle_dir(),
            store,
            expected_account: expected,
        });
    })
    .await
    .with_storage();
    dedicated.serve(&rig.mock);
    let ca = rig.dir.sockets().join("mock-ca.pem");
    sdk::redirect_live_launches_to(Some(LoopbackUpstream::new(rig.mock.addr, ca).unwrap()));
    let fx = Fx::chat(rig, Some(root)).await;
    assert_eq!(fx.rig.mock.requests().len(), 1);
    let held = fx.hold_session();
    let before = fx.copy(&held);

    let other = profile::Profile::create(
        &fx._keep.as_ref().unwrap().path().join("other"),
        "max",
        false,
    );
    fx.rig
        .mock
        .oauth_profile(other.service_profile(json!(false)));
    let refused = fx.ask("who are you?").await.unwrap_err();
    assert!(
        matches!(refused, BtwError::ProviderFailed(_)),
        "{refused:?}"
    );
    sdk::wait_retired().await;
    assert_eq!(
        fx.rig.mock.requests().len(),
        1,
        "the fork was sent a request under another account"
    );
    assert_eq!(fx.copy(&held), before);
    drop(held);
    sdk::redirect_live_launches_to(None);
    fx.end().await;
}

#[allow(dead_code)]
fn unused(_: &Path, _: &Arc<()>, _: Value) {}
