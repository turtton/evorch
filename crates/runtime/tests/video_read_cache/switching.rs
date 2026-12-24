//! The boundaries between astra and a member that cannot read video (E2, E3, E8, E10).
//!
//! A switch to a member that cannot read video is a boundary (B): the declaration goes, native
//! items become text, the video reference becomes a note. The wire assertions below do not call
//! the runtime's projection: they state the video items' projection themselves, item by item,
//! and look for it in the request the mock received. The members serve different models, so the
//! rest of the boundary request may be rebuilt (AGENTS.md "Role-chain model switch") and is not
//! compared; it keeps the run's `prompt_cache_key`, and the next request reuses its prefix (P).

use event_bus::AgentRunPhase;
use serde_json::Value;

use super::*;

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
                    .is_some_and(|output| output.contains("attached in the next user message"))
                    && item["call_id"] == "call-read" =>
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

/// Whether [`forward`] changes or drops `item`: a native video item, the clip's `read` result
/// that attaches it, or the message that carries the video reference.
fn is_video_item(item: &Value) -> bool {
    item["type"]
        .as_str()
        .is_some_and(|kind| kind.starts_with("video_"))
        || (item["type"] == "function_call_output"
            && item["call_id"] == "call-read"
            && item["output"]
                .as_str()
                .is_some_and(|output| output.contains("attached in the next user message")))
        || item["content"].as_array().is_some_and(|content| {
            content
                .iter()
                .any(|part| part["type"] == "input_video_reference")
        })
}

/// B, video items only: every video item `astra` sends reaches `plain` as its projection, in the
/// same order.
fn assert_video_items_projected(astra: &Value, plain: &Value, clip: &str) {
    let video: Vec<Value> = input(astra)
        .iter()
        .filter(|item| is_video_item(item))
        .cloned()
        .collect();
    let projected = forward(&video, clip);
    assert!(!projected.is_empty(), "astra sent no video item");
    let mut rest = input(plain).iter();
    for item in &projected {
        assert!(
            rest.any(|sent| sent == item),
            "the projection of a video item is missing or out of order: {item}"
        );
    }
}

/// The same logical cache affinity on both sides of a boundary.
pub(super) fn assert_same_affinity(before: &Value, after: &Value) {
    assert!(before["prompt_cache_key"].is_string(), "{before}");
    assert_eq!(
        before["prompt_cache_key"], after["prompt_cache_key"],
        "the boundary keeps the run's cache affinity key"
    );
}

/// B, astra to a member that cannot read video: the declaration goes and the video items are
/// projected; the rest of the request may be rebuilt for the other model.
pub(super) fn assert_switch_projection(astra: &Value, plain: &Value, clip: &str) {
    assert!(declares_video(astra) && !declares_video(plain));
    assert_eq!(astra["model"], ASTRA);
    assert_eq!(plain["model"], PLAIN);
    assert_same_affinity(astra, plain);
    assert_video_items_projected(astra, plain, clip);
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

/// B, a member that cannot read video back to astra: the video items plain was sent are the
/// projection of the native items astra now gets back, and the declaration is back.
pub(super) fn assert_restored(plain: &Value, astra: &Value, clip: &str) {
    assert!(!declares_video(plain) && declares_video(astra));
    assert_same_affinity(plain, astra);
    assert_video_items_projected(astra, plain, clip);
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
    astra_with_a_video_history_ending(world, "It is a test pattern.").await
}

/// [`astra_with_a_video_history`] whose last answer is `answer`.
pub(super) async fn astra_with_a_video_history_ending(world: &mut World, answer: &str) -> RunId {
    let run = world.start("Look at the clip");
    let video_id = open_clip(world, run).await;
    world.astra.enqueue([
        video_call("meta", metadata_item("vc-meta", &video_id)),
        video_call("frames", read_item("vc-frames", &video_id)),
        text("described", ASTRA, answer),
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

/// E9: an ordinary image read in the same history keeps its result and its image as they were
/// when the history is projected for a member that cannot read video (B), and the turn after
/// it reuses the new prefix (P). (The mock streams one call per response, so the mixed batch
/// itself is covered by the projection unit tests.)
#[tokio::test]
async fn an_image_read_beside_native_video_items_is_left_as_it_was_at_a_switch() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| {
        vec![
            text("plain-1", PLAIN, "Summary."),
            text("plain-2", PLAIN, "More."),
        ]
    });
    let png = world.root.join("a.png");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=16x16:rate=1",
        ])
        .args(["-frames:v", "1"])
        .arg(&png)
        .status()
        .unwrap();
    assert!(status.success());
    let clip = world.clip();
    let run = astra_with_a_video_history(&mut world).await;
    world.astra.enqueue([
        read_call(7, "call-png", &png.display().to_string()),
        text("seen", ASTRA, "A test pattern again."),
    ]);
    world.turn(run, "And this image").await;
    world.astra.fail_responses(0, 3, service_unavailable());
    world.turn(run, "Summarize").await;
    world.turn(run, "And more").await;

    let astra = world.astra_requests();
    let plain = world.plain_requests();
    let boundary = &astra[astra
        .iter()
        .position(|r| item_types(r).contains(&"video_read_call".into()))
        .unwrap()..];
    assert_switch_projection(boundary.last().unwrap(), &plain[0], &clip);
    let image_result = |request: &Value| {
        let items = input(request);
        let at = items
            .iter()
            .position(|item| {
                item["call_id"] == "call-png" && item["type"] == "function_call_output"
            })
            .expect("the image read's result");
        items[at..=at + 1].to_vec()
    };
    assert_eq!(image_result(&plain[0]), image_result(astra.last().unwrap()));
    assert!(
        serde_json::to_string(&image_result(&plain[0]))
            .unwrap()
            .contains("input_image"),
        "the image is still an image"
    );
    let usage = world.usage();
    assert_post_boundary(&plain, &usage[usage.len() - 2..]);
}

/// E3b: the chain comes back to astra when the member that took over fails: the declaration and
/// the native history are back (B), then an ordinary turn (P).
#[tokio::test]
async fn a_chain_that_comes_back_to_astra_restores_the_declaration_and_the_native_history() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| vec![text("plain-1", PLAIN, "Summary.")]);
    let clip = world.clip();
    let run = astra_with_a_video_history(&mut world).await;
    world.astra.fail_responses(0, 3, service_unavailable());
    world.turn(run, "Summarize").await;
    let on_plain = world.plain_requests().len();
    world.plain.fail_responses(0, 3, service_unavailable());
    world.astra.enqueue([
        text("back", ASTRA, "Back on astra."),
        text("again", ASTRA, "Still astra."),
    ]);
    world.turn(run, "Come back").await;
    world.turn(run, "And again").await;

    let astra = world.astra_requests();
    let plain = world.plain_requests();
    assert_eq!(on_plain, 1);
    let boundary = &astra[astra.len() - 2];
    assert_restored(&plain[0], boundary, &clip);
    let usage = world.usage();
    assert_post_boundary(&astra[astra.len() - 2..], &usage[usage.len() - 2..]);
}
