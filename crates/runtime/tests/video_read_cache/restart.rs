//! Restart and compaction around a run that read video (E4, E5).

use event_bus::AgentRunPhase;

use super::switching::{assert_post_boundary, astra_with_a_video_history, opening};
use super::*;

/// E4 (N): a restart on the same build is not a boundary. The restored run declares the tool
/// again and its native history is replayed as it was sent.
#[tokio::test]
async fn a_restart_on_the_same_build_keeps_the_native_history_and_the_declaration() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| Vec::new());
    let run = astra_with_a_video_history(&mut world).await;
    world.astra.enqueue([
        text("restored", ASTRA, "Restored."),
        text("again", ASTRA, "Still here."),
    ]);
    world.restart(run).await;
    world
        .runtime
        .continue_goal(run, "After the restart".into(), keep_alive())
        .unwrap();
    world.until(run, AgentRunPhase::Waiting).await;
    world.turn(run, "And again").await;

    let requests = world.astra_requests();
    assert!(requests.iter().all(declares_video));
    assert_normal_turns(&requests, &world.usage());
    assert_eq!(world.astra.remaining_scripts(), 0);
}

/// E5: a compaction is the one history replacement. The tool stays declared (the run still
/// holds a video reference in its raw history), no video item survives in the replacement, and
/// the next turn reuses the new prefix (P).
#[tokio::test]
async fn a_compaction_replaces_the_history_once_and_the_new_prefix_is_reused() {
    if skipped() {
        return;
    }
    let mut world = world(opening, |_| Vec::new());
    let run = astra_with_a_video_history(&mut world).await;
    let before = world.astra_requests().len();
    world.astra.enqueue([
        text("compacted", ASTRA, "After the compaction."),
        text("reused", ASTRA, "Next turn."),
    ]);
    world.runtime.compact(run).unwrap();
    world.turn(run, "Continue after compaction").await;
    world.turn(run, "And once more").await;

    let requests = world.astra_requests();
    let last_before = &requests[before - 1];
    let boundary = &requests[before];
    let next = &requests[before + 1];
    assert!(declares_video(boundary), "the tool is still declared");
    assert_eq!(boundary["tools"], last_before["tools"]);
    assert_eq!(
        boundary["prompt_cache_key"],
        last_before["prompt_cache_key"]
    );
    assert!(
        assert_append_only(PROTOCOL, last_before, boundary).is_err(),
        "a compaction replaces the sent history"
    );
    let replaced = serde_json::to_string(boundary).unwrap();
    assert!(
        !replaced.contains("input_video_reference")
            && item_types(boundary)
                .iter()
                .all(|kind| !kind.starts_with("video_")),
        "no video item survives in the replacement"
    );
    let usage = world.usage();
    assert_post_boundary(&requests[before..], &usage[before..]);
    assert_append_only(PROTOCOL, boundary, next).unwrap();
}
