//! A refused response never ends the run (T1, T3, T4), and a run whose history holds an older
//! ordinary call under a reserved video name keeps its wire (E11, T5).

use std::fmt::Write as _;
use std::sync::Mutex;

use event_bus::{AgentRunPhase, EventKind, ToolEvent};
use providers::message::video::READ_CALL;
use providers::message::{ContentBlock, Message, Role as MessageRole, ToolResultContent};
use tracing_subscriber::layer::{Context, SubscriberExt};

use super::switching::{assert_same_affinity, opening};
use super::*;

fn started_tools(world: &World) -> usize {
    world
        .events
        .iter()
        .filter(|event| matches!(event.kind, EventKind::Tool(ToolEvent::ToolStarted { .. })))
        .count()
}

/// A native video call before this run has read any video: the run never offered it.
fn too_early() -> ScriptedResponse {
    video_call("early", metadata_item("early-call", "vid-not-read-yet"))
}

fn assert_refused(world: &World, started_before: usize, reason: &str, code: &str) {
    assert!(
        reason.starts_with(&format!("video_read: {code} ")),
        "{reason}"
    );
    assert!(
        reason.ends_with("Continue or send a new message to go on in this run."),
        "{reason}"
    );
    assert_eq!(started_tools(world), started_before, "nothing ran");
}

/// T1 (c): a native call before any video was read is refused with a reason; the run goes on
/// from a new input, and the refused response is not in the history.
#[tokio::test]
async fn a_native_call_before_any_video_was_read_is_refused_and_the_run_goes_on() {
    if skipped() {
        return;
    }
    let mut world = world(
        |_| vec![too_early(), text("fine", ASTRA, "Understood.")],
        |_| Vec::new(),
    );
    let run = world.start("Look at the video");
    let (phase, reason) = world.settle(run).await;
    assert_eq!(phase, AgentRunPhase::Error);
    assert_refused(&world, 0, &reason.unwrap(), "unauthorized");
    assert_eq!(
        world.astra_requests().len(),
        1,
        "no request follows the refusal"
    );

    world
        .runtime
        .continue_goal(run, "Try again".into(), keep_alive())
        .unwrap();
    world.until(run, AgentRunPhase::Waiting).await;
    let requests = world.astra_requests();
    assert_eq!(requests.len(), 2);
    assert_append_only(PROTOCOL, &requests[0], &requests[1]).unwrap();
    assert!(
        !serde_json::to_string(&requests[1])
            .unwrap()
            .contains("early-call"),
        "the refused response never entered the history"
    );
    let usage = world.usage();
    assert!(usage[1].1 >= usage[0].0);
}

/// T1 (b): the same refusal in a conversation, continued with `resume_chat`.
#[tokio::test]
async fn a_conversation_goes_on_with_resume_chat_after_a_refusal() {
    if skipped() {
        return;
    }
    let mut world = world(
        |_| vec![too_early(), text("fine", ASTRA, "Understood.")],
        |_| Vec::new(),
    );
    let run = world
        .runtime
        .delegate_chat(
            "video-thread",
            Role::Worker,
            "Look at the video".into(),
            RunConfig {
                conversation: true,
                ..keep_alive()
            },
        )
        .unwrap();
    let (phase, reason) = world.settle(run).await;
    assert_eq!(phase, AgentRunPhase::Error);
    assert_refused(&world, 0, &reason.unwrap(), "unauthorized");

    world
        .runtime
        .resume_chat(
            run,
            RunConfig {
                conversation: true,
                ..keep_alive()
            },
        )
        .unwrap();
    world.until(run, AgentRunPhase::Waiting).await;
    assert_eq!(world.astra_requests().len(), 2);
}

/// T3: a child that was refused tells its parent, and the parent's next message to it goes on.
#[tokio::test]
async fn a_refused_child_reports_to_its_parent_and_goes_on_when_it_is_sent_a_message() {
    if skipped() {
        return;
    }
    let mut world = world(
        |_| {
            vec![
                text("parent-ready", ASTRA, "Parent ready."),
                too_early(),
                text("parent-told", ASTRA, "The child failed."),
                text("child-again", ASTRA, "Child is fine."),
            ]
        },
        |_| Vec::new(),
    );
    let parent = world.start("Parent");
    world.until(parent, AgentRunPhase::Waiting).await;
    let child = world
        .runtime
        .delegate_background_as_child(parent, Role::Worker, "Child", keep_alive())
        .unwrap();
    let (phase, reason) = world.settle(child).await;
    assert_eq!(phase, AgentRunPhase::Error);
    assert_refused(&world, 0, &reason.unwrap(), "unauthorized");
    world.until(parent, AgentRunPhase::Waiting).await;
    let told = world.astra_requests();
    assert!(
        serde_json::to_string(told.last().unwrap())
            .unwrap()
            .contains("failed: video_read: unauthorized"),
        "the parent is told why the child failed"
    );

    world
        .runtime
        .send_agent_message(
            parent,
            child,
            event_bus::AgentMessageKind::Send,
            "Carry on",
            None,
        )
        .unwrap();
    world.until(child, AgentRunPhase::Waiting).await;
    assert_eq!(world.astra.remaining_scripts(), 0);
}

/// T4: a call that reuses the ID of a native call is refused, whichever member the run is on.
#[tokio::test]
async fn a_call_reusing_a_native_call_id_is_refused_and_the_history_is_unchanged() {
    if skipped() {
        return;
    }
    for on_plain in [false, true] {
        let mut world = world(opening, |_| {
            vec![
                ScriptedResponse::tool_call(
                    "reused",
                    PLAIN,
                    0,
                    "native-id",
                    "read",
                    [json!({"path": "clip.mp4"}).to_string()],
                ),
                text("after", PLAIN, "Fine."),
            ]
        });
        let run = world.start("Look at the clip");
        let video_id = open_clip(&mut world, run).await;
        world.astra.enqueue([
            video_call("meta", metadata_item("native-id", &video_id)),
            text("described", ASTRA, "Metadata."),
        ]);
        world.turn(run, "Metadata please").await;
        let before = world.astra_requests().len();
        let started = started_tools(&world);
        if on_plain {
            world.select(run, "plain", PLAIN);
        } else {
            world.astra.enqueue([
                read_call(9, "native-id", &world.clip()),
                text("after", ASTRA, "Fine."),
            ]);
        }
        world
            .runtime
            .send_message(run, "Read it again".into())
            .unwrap();
        let (phase, reason) = world.settle(run).await;
        assert_eq!(phase, AgentRunPhase::Error);
        assert_refused(&world, started, &reason.unwrap(), "duplicate_id");

        world
            .runtime
            .continue_goal(run, "Carry on".into(), keep_alive())
            .unwrap();
        world.until(run, AgentRunPhase::Waiting).await;
        let (refused, next) = if on_plain {
            let plain = world.plain_requests();
            (plain[0].clone(), plain[1].clone())
        } else {
            let astra = world.astra_requests();
            (astra[before].clone(), astra[before + 1].clone())
        };
        assert_append_only(PROTOCOL, &refused, &next).unwrap();
        assert!(
            serde_json::to_string(&next)
                .unwrap()
                .matches("native-id")
                .count()
                == serde_json::to_string(&refused)
                    .unwrap()
                    .matches("native-id")
                    .count(),
            "the refused call is not in the history"
        );
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<(String, String)>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, "{}={value:?} ", field.name());
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0
            .lock()
            .unwrap()
            .push((event.metadata().target().to_owned(), fields.0));
    }
}

fn old_ordinary_call() -> Vec<Message> {
    let text = |role, text: &str| Message {
        role,
        content: vec![ContentBlock::Text { text: text.into() }],
    };
    vec![
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolUse {
                id: "old-call".into(),
                name: READ_CALL.into(),
                input: json!({"video_id": "gone"}),
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "old-call".into(),
                content: vec![ToolResultContent::Text {
                    text: "Unknown tool".into(),
                }],
                is_error: true,
            }],
        },
        text(MessageRole::Assistant, "That tool is not available."),
    ]
}

/// B between the two members, which serve different models: the boundary request may be rebuilt
/// (AGENTS.md "Role-chain model switch"), but it keeps the run's cache affinity key and sends the
/// older call as the ordinary call it was, not as a projected native item.
fn assert_old_call_crosses_unprojected(before: &Value, after: &Value) {
    assert_ne!(before["model"], after["model"]);
    assert_same_affinity(before, after);
    for kind in ["function_call", "function_call_output"] {
        assert!(
            input(after)
                .iter()
                .any(|item| item["type"] == kind && item["call_id"] == "old-call"),
            "the older call's {kind} is sent as it was: {after}"
        );
    }
}

/// E11 and T5: an older ordinary call under a reserved name means video reading is not offered
/// to the run, from the first request after the update on. Neither a restart nor a switch of
/// the member offers it: no declaration, no projection, one saved log line for the one
/// incarnation that restored the run.
#[tokio::test]
async fn a_history_with_an_older_ordinary_reserved_call_never_offers_video_reading() {
    if skipped() {
        return;
    }
    let captured = Captured::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
    let mut world = world(
        |_| {
            vec![
                text("on-astra", ASTRA, "Astra."),
                text("again", ASTRA, "Again."),
            ]
        },
        |_| {
            vec![
                text("hello", PLAIN, "Hello."),
                text("restored", PLAIN, "Restored."),
                text("plain-again", PLAIN, "Plain again."),
                text("plain-normal", PLAIN, "Plain normal."),
            ]
        },
    );
    let run = world.start_on("plain", PLAIN, "Hi");
    world.until(run, AgentRunPhase::Waiting).await;
    world.stop(run).await;
    world.append_saved_messages(run, old_ordinary_call());
    world.reopen();
    world
        .runtime
        .continue_goal(run, "After the update".into(), keep_alive())
        .unwrap();
    world.until(run, AgentRunPhase::Waiting).await;
    world.select(run, "astra", ASTRA);
    world.turn(run, "On astra").await;
    world.turn(run, "Once more").await;
    world.select(run, "plain", PLAIN);
    world.turn(run, "Back on plain").await;
    world.turn(run, "Once more on plain").await;

    let astra = world.astra_requests();
    let plain = world.plain_requests();
    assert_eq!((astra.len(), plain.len()), (2, 4));
    assert!(
        astra
            .iter()
            .chain(&plain)
            .all(|request| !declares_video(request)),
        "video reading is never offered"
    );
    let sent = serde_json::to_string(&plain[1]).unwrap();
    assert!(
        sent.contains(READ_CALL) && sent.contains("old-call"),
        "the older call goes out as the ordinary call it was: {sent}"
    );
    // N after the restore, B to astra, N, B back.
    assert_append_only(PROTOCOL, &plain[0], &plain[1]).unwrap();
    assert_old_call_crosses_unprojected(&plain[1], &astra[0]);
    assert_append_only(PROTOCOL, &astra[0], &astra[1]).unwrap();
    assert_old_call_crosses_unprojected(&astra[1], &plain[2]);
    // The ordinary turn after the last boundary appends to what that boundary sent.
    assert_append_only(PROTOCOL, &plain[2], &plain[3]).unwrap();
    let usage = world.usage();
    assert!(
        usage[1].1 >= usage[0].0,
        "the restored run's request is a cache hit"
    );
    assert!(
        usage[3].1 >= usage[2].0,
        "so is the ordinary turn after the switch"
    );
    assert!(
        usage[5].1 >= usage[4].0,
        "and the ordinary turn after the switch back covers the whole input of the boundary request"
    );
    let lines = captured.0.lock().unwrap().clone();
    let unavailable: Vec<_> = lines
        .iter()
        .filter(|(target, _)| target == runtime::compose::video::UNAVAILABLE_HISTORY_LOG_TARGET)
        .collect();
    assert_eq!(
        unavailable.len(),
        1,
        "one line for the one incarnation that restored the run: {lines:?}"
    );
    assert!(
        unavailable[0].1.contains(&format!("run_id={run}")),
        "{unavailable:?}"
    );
}

/// A native call counts against `max_tool_calls` like any other call: with a cap of two, the
/// opening `read` and one native call use it up, and the next call never runs.
#[tokio::test]
async fn native_calls_count_against_the_tool_call_budget() {
    if skipped() {
        return;
    }
    let mut world = world_with(
        "[budget]\nmax_tool_calls = 2\n",
        false,
        None,
        opening,
        |_| Vec::new(),
    );
    let run = world.start("Look at the clip");
    let video_id = open_clip(&mut world, run).await;
    world.astra.enqueue([
        video_call("meta", metadata_item("vc-meta", &video_id)),
        video_call("frames", read_item("vc-frames", &video_id)),
        text("described", ASTRA, "Never reached."),
    ]);
    world
        .runtime
        .send_message(run, "Describe it".into())
        .unwrap();
    let (phase, reason) = world.settle(run).await;
    assert_ne!(
        phase,
        AgentRunPhase::Waiting,
        "the budget ended the run: {reason:?}"
    );
    assert!(
        reason
            .as_deref()
            .is_some_and(|reason| reason.contains("max_tool_calls")),
        "{reason:?}"
    );
    assert_eq!(
        world.astra.remaining_scripts(),
        2,
        "the frames call and the answer were never asked for"
    );
}

/// A runtime that records a benchmark has no video access in its runs, so the model is not
/// offered video reading: the wire of such a run is what it was without the feature.
#[tokio::test]
async fn a_benchmark_runtime_never_offers_video_reading() {
    if skipped() {
        return;
    }
    let mut world = world_with(
        "",
        true,
        None,
        |_| vec![text("answer", ASTRA, "Nothing to see.")],
        |_| Vec::new(),
    );
    let run = world.start("Hello");
    let (phase, reason) = world.settle(run).await;
    assert_eq!(phase, AgentRunPhase::Waiting, "{reason:?}");
    let astra = world.astra_requests();
    assert_eq!(astra.len(), 1);
    assert!(
        !declares_video(&astra[0]),
        "the declaration is absent in benchmark mode"
    );
}
