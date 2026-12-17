//! The boundaries between astra and a member that cannot read video (E2, E3, E8, E10).
//!
//! A switch to a member that cannot read video is a boundary (B): the declaration goes, native
//! items become text, the video reference becomes a note. The wire assertions below do not call
//! the runtime's projection: they state the allowed change themselves, item by item, and
//! compare it with the request the mock received.

use event_bus::AgentRunPhase;
use serde_json::Value;

use super::*;

const DECLARATION: &str = "video_read";

fn wire_text(role: &str, kind: &str, text: String) -> Value {
    json!({"type":"message","role":role,"content":[{"type":kind,"text":text}]})
}

/// What the wire may do to a history that goes from astra to a member that cannot read video,
/// stated from the wire shapes alone.
pub(super) fn forward(items: &[Value], clip: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for item in items {
        match item["type"].as_str().unwrap_or("message") {
            "video_metadata_call" | "video_read_call" => out.push(wire_text(
                "assistant",
                "output_text",
                format!(
                    "[native video call id={}; not available to this model]\n{item}",
                    item["call_id"].as_str().unwrap()
                ),
            )),
            "video_metadata_call_output" => out.push(wire_text(
                "user",
                "input_text",
                format!(
                    "[native video result id={} is_error=false]\n{}",
                    item["call_id"].as_str().unwrap(),
                    item["output"]
                ),
            )),
            "video_read_call_output" => {
                let frames = item["output"]["frames"].as_array().unwrap();
                let listed: Vec<Value> = frames
                    .iter()
                    .map(|frame| json!({"timestamp_seconds": frame["timestamp_seconds"]}))
                    .collect();
                out.push(wire_text(
                    "user",
                    "input_text",
                    format!(
                        "[native video result id={} is_error=false]\n{}{}",
                        item["call_id"].as_str().unwrap(),
                        json!({"frames": listed}),
                        "\n[image image/jpeg]".repeat(frames.len())
                    ),
                ));
            }
            "function_call_output"
                if item["output"]
                    .as_str()
                    .is_some_and(|output| output.contains("attached in the next user message")) =>
            {
                let output = item["output"].as_str().unwrap();
                let (head, _) = output.rsplit_once('\n').unwrap();
                out.push(
                    json!({"type":"function_call_output","call_id":item["call_id"],
                    "output": format!("{head}\n[video video/mp4: {clip}]")}),
                );
            }
            "message"
                if item["content"].as_array().is_some_and(|content| {
                    content
                        .iter()
                        .any(|part| part["type"] == "input_video_reference")
                }) => {}
            _ => out.push(item.clone()),
        }
    }
    out
}

fn without_input_and_tools(request: &Value) -> Value {
    let mut rest = request.clone();
    rest["input"] = Value::Null;
    rest["tools"] = Value::Null;
    rest["model"] = Value::Null;
    rest
}

fn tools_without_declaration(request: &Value) -> Vec<Value> {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["type"] != DECLARATION)
        .cloned()
        .collect()
}

/// B, astra to a member that cannot read video: nothing but the five changes the contract allows.
pub(super) fn assert_switch_projection(astra: &Value, plain: &Value, clip: &str) {
    assert!(declares_video(astra) && !declares_video(plain));
    assert_eq!(astra["model"], ASTRA);
    assert_eq!(plain["model"], PLAIN);
    assert_eq!(
        without_input_and_tools(astra),
        without_input_and_tools(plain),
        "instructions, settings and the cache affinity key stay as they were"
    );
    assert_eq!(
        tools_without_declaration(astra),
        plain["tools"].as_array().unwrap().clone()
    );
    let projected = forward(input(astra), clip);
    assert!(input(plain).len() >= projected.len());
    assert_eq!(projected[..], input(plain)[..projected.len()]);
    let serialized = serde_json::to_string(plain).unwrap();
    for reserved in ["openai.video", "input_video_reference"] {
        assert!(
            !serialized.contains(reserved),
            "{reserved} left in the request"
        );
    }
    assert!(
        item_types(plain)
            .iter()
            .all(|kind| !kind.starts_with("video_")),
        "no native item is left: {:?}",
        item_types(plain)
    );
}

/// B, a member that cannot read video back to astra: what plain was sent is the projection of
/// what astra now gets, and the declaration is back.
pub(super) fn assert_restored(plain: &Value, astra: &Value, clip: &str) {
    assert!(!declares_video(plain) && declares_video(astra));
    assert_eq!(
        without_input_and_tools(plain),
        without_input_and_tools(astra),
        "instructions, settings and the cache affinity key stay as they were"
    );
    assert_eq!(
        tools_without_declaration(astra),
        plain["tools"].as_array().unwrap().clone()
    );
    let projected = forward(input(astra), clip);
    assert_eq!(projected[..input(plain).len()], input(plain)[..]);
    assert!(
        item_types(astra)
            .iter()
            .any(|kind| kind == "video_metadata_call"),
        "the native items are native again"
    );
}

/// P: the request after a boundary extends the boundary's request and the cache covers it.
pub(super) fn assert_post_boundary(requests: &[Value], usage: &[(u64, u64)]) {
    assert_append_only(PROTOCOL, &requests[0], &requests[1]).unwrap();
    assert!(
        usage[1].1 >= usage[0].0,
        "cached tokens {} do not cover the boundary request's input {}",
        usage[1].1,
        usage[0].0
    );
}

/// Opens the clip, asks for metadata and frames, and returns the run waiting after that.
pub(super) async fn astra_with_a_video_history(world: &mut World) -> RunId {
    let run = world.start("Look at the clip");
    let video_id = open_clip(world, run).await;
    world.astra.enqueue([
        video_call("meta", metadata_item("vc-meta", &video_id)),
        video_call("frames", read_item("vc-frames", &video_id)),
        text("described", ASTRA, "It is a test pattern."),
    ]);
    world.turn(run, "Describe it").await;
    run
}

pub(super) fn opening(clip: &str) -> Vec<ScriptedResponse> {
    vec![
        read_call(0, "call-read", clip),
        text("opened", ASTRA, "I opened the clip."),
    ]
}

/// E2: astra fails and the chain moves to the member that cannot read video (B), then an
/// ordinary turn on it (P).
#[tokio::test]
async fn a_fallback_to_a_member_that_cannot_read_video_projects_the_history() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| {
        vec![
            text("plain-1", PLAIN, "Summary."),
            text("plain-2", PLAIN, "More."),
        ]
    });
    let clip = world.clip();
    let run = astra_with_a_video_history(&mut world).await;
    let astra_before = world.astra_requests().len();
    world.astra.fail_responses(0, 3, service_unavailable());
    world.turn(run, "Summarize").await;
    world.turn(run, "And more").await;

    let astra = world.astra_requests();
    let plain = world.plain_requests();
    assert!(astra.len() > astra_before, "astra was tried first");
    assert_eq!(plain.len(), 2);
    assert_switch_projection(astra.last().unwrap(), &plain[0], &clip);
    let usage = world.usage();
    assert_post_boundary(&plain, &usage[usage.len() - 2..]);
    assert!(plain.iter().all(|request| !declares_video(request)));
    assert_eq!(world.plain.remaining_scripts(), 0);
}

/// E8: the human picks the member that cannot read video after astra read a video.
#[tokio::test]
async fn a_human_choosing_a_member_that_cannot_read_video_projects_the_history() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| {
        vec![
            text("plain-1", PLAIN, "Summary."),
            text("plain-2", PLAIN, "More."),
        ]
    });
    let clip = world.clip();
    let run = astra_with_a_video_history(&mut world).await;
    world.select(run, "plain", PLAIN);
    world.turn(run, "Summarize").await;
    world.turn(run, "And more").await;

    let astra = world.astra_requests();
    let plain = world.plain_requests();
    assert_eq!(plain.len(), 2);
    assert_switch_projection(&astra[astra.len() - 1], &plain[0], &clip);
    let usage = world.usage();
    assert_post_boundary(&plain, &usage[usage.len() - 2..]);
}

/// E3a: after a projected turn the human chooses astra again, and the native history is back (B),
/// then an ordinary turn (P).
#[tokio::test]
async fn choosing_astra_again_restores_the_declaration_and_the_native_history() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| vec![text("plain-1", PLAIN, "Summary.")]);
    let clip = world.clip();
    let run = astra_with_a_video_history(&mut world).await;
    world.select(run, "plain", PLAIN);
    world.turn(run, "Summarize").await;
    world.astra.enqueue([
        text("back", ASTRA, "Back on astra."),
        text("again", ASTRA, "Still astra."),
    ]);
    world.select(run, "astra", ASTRA);
    world.turn(run, "Welcome back").await;
    world.turn(run, "And again").await;

    let astra = world.astra_requests();
    let plain = world.plain_requests();
    let boundary = &astra[astra.len() - 2];
    assert_restored(&plain[0], boundary, &clip);
    let usage = world.usage();
    assert_post_boundary(&astra[astra.len() - 2..], &usage[usage.len() - 2..]);
}

/// E10: a reserved name on a member that cannot read video is refused before it joins the
/// history, nothing runs, and the run goes on from a new input with an ordinary turn.
#[tokio::test]
async fn a_reserved_call_without_a_declaration_is_refused_and_the_run_goes_on() {
    if skipped() {
        return;
    }
    let mut world = world(
        |_| Vec::new(),
        |_| {
            vec![
                ScriptedResponse::tool_call(
                    "bad",
                    PLAIN,
                    0,
                    "call-bad",
                    providers::message::video::READ_CALL,
                    [r#"{"type":"video_read_call","execution":"client"}"#.to_owned()],
                ),
                text("fine", PLAIN, "Understood."),
            ]
        },
    );
    let run = world.start_on("plain", PLAIN, "Read the clip");
    let (phase, reason) = world.settle(run).await;
    assert_eq!(phase, AgentRunPhase::Error);
    let reason = reason.expect("the refusal says why");
    assert!(
        reason.starts_with("video_read: unauthorized call_id=call-bad"),
        "{reason}"
    );
    assert_eq!(
        world.plain_requests().len(),
        1,
        "no request follows the refusal"
    );
    let started = world
        .events
        .iter()
        .filter(|event| {
            matches!(
                event.kind,
                EventKind::Tool(event_bus::ToolEvent::ToolStarted { .. })
            )
        })
        .count();
    assert_eq!(started, 0, "nothing ran");

    world
        .runtime
        .continue_goal(run, "Try again".into(), keep_alive())
        .unwrap();
    world.until(run, AgentRunPhase::Waiting).await;
    let plain = world.plain_requests();
    assert_eq!(plain.len(), 2);
    assert_append_only(PROTOCOL, &plain[0], &plain[1]).unwrap();
    assert!(
        !serde_json::to_string(&plain[1])
            .unwrap()
            .contains("video_read_call"),
        "the refused response never entered the history"
    );
    let usage = world.usage();
    assert!(usage[1].1 >= usage[0].0);
}
