//! Restart and compaction around a run that read video (E4, E5).

use event_bus::AgentRunPhase;

use mock_openai::cache_contract::assert_new_checkpoint;

use super::switching::{
    assert_post_boundary, assert_same_affinity, astra_with_a_video_history,
    astra_with_a_video_history_ending, opening,
};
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

/// E5: the switch to a member with a smaller window compacts the history (one new checkpoint),
/// and coming back compacts nothing. Coming back to astra restores the declaration although the
/// video reference is gone from the compacted window. The members serve different models, so
/// each boundary request may otherwise be rebuilt (AGENTS.md "Role-chain model switch"); it
/// keeps the run's cache affinity key, and the next ordinary turn reuses the prefix the boundary
/// sent (P), on the wire and in the mock cache.
#[tokio::test]
async fn a_switch_that_compacts_projects_once_and_each_new_prefix_is_reused() {
    if skipped() {
        return;
    }
    let mut world = world_with("", false, Some(SMALL_WINDOW), opening, |_| {
        vec![
            text("plain-1", PLAIN, "Summary."),
            text("plain-2", PLAIN, "More."),
        ]
    });
    let big = "old analysis that can be summarized ".repeat(4_000);
    let run = astra_with_a_video_history_ending(&mut world, &big).await;
    let last_astra = world.astra_requests().last().unwrap().clone();
    assert!(declares_video(&last_astra));

    // The switch: the new member's window forces a compaction before its first request.
    world.select(run, "plain", PLAIN);
    world.turn(run, "Summarize").await;
    world.turn(run, "And more").await;
    let compactions = world.compactions(run);
    let [(event_bus::CompactionReason::ModelSwitch, checkpoint)] = &compactions[..] else {
        panic!("one compaction at the switch was expected: {compactions:?}");
    };
    let plain = world.plain_requests();
    assert_eq!(plain.len(), 2);
    assert_new_checkpoint(PROTOCOL, &last_astra, &plain[0], checkpoint).unwrap();
    assert!(!declares_video(&plain[0]));
    assert_same_affinity(&last_astra, &plain[0]);
    let serialized = serde_json::to_string(&plain[0]).unwrap();
    assert!(
        !serialized.contains("openai.video")
            && !serialized.contains("input_video_reference")
            && item_types(&plain[0])
                .iter()
                .all(|kind| !kind.starts_with("video_")),
        "no video item survives the replacement: {:?}",
        item_types(&plain[0])
    );
    let usage = world.usage();
    assert_post_boundary(&plain, &usage[usage.len() - 2..]);

    // Back to astra: the declaration returns on the compacted history (B), then P.
    let astra_seen = world.astra_requests().len();
    world.astra.enqueue([
        text("back", ASTRA, "Back on astra."),
        text("again", ASTRA, "Still astra."),
    ]);
    world.select(run, "astra", ASTRA);
    world.turn(run, "Back").await;
    world.turn(run, "Once more").await;
    assert_eq!(
        world.compactions(run).len(),
        1,
        "coming back compacts nothing"
    );
    let astra = world.astra_requests();
    let back = &astra[astra_seen..];
    assert_eq!(back.len(), 2);
    assert!(declares_video(&back[0]) && declares_video(&back[1]));
    assert_same_affinity(&plain[1], &back[0]);
    let usage = world.usage();
    assert_post_boundary(back, &usage[usage.len() - 2..]);
    assert_eq!(world.plain.remaining_scripts(), 0);
}
