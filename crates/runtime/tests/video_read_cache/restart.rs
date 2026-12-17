//! Restart and compaction around a run that read video (E4, E5).

use event_bus::AgentRunPhase;

use mock_openai::cache_contract::assert_compaction_transition;
use serde_json::json;

use super::switching::{
    assert_post_boundary, astra_with_a_video_history, astra_with_a_video_history_ending, opening,
    tools_without_declaration, without_input_and_tools,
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

/// E5: the switch to a member with a smaller window compacts the history (the one history
/// replacement of that boundary), and so does nothing else. Coming back to astra restores the
/// declaration although the video reference is gone from the compacted window. After each of
/// the two boundaries the next ordinary turn reuses the prefix the boundary sent (P), on the
/// wire and in the mock cache.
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
    // What astra would have sent as the member that cannot read video: only the model and the
    // declaration differ, then the compaction is the single replacement of the history.
    let mut astra_as_plain = last_astra.clone();
    astra_as_plain["model"] = json!(PLAIN);
    astra_as_plain["tools"] = json!(tools_without_declaration(&last_astra));
    assert_compaction_transition(PROTOCOL, &astra_as_plain, &plain[0], checkpoint).unwrap();
    assert!(!declares_video(&plain[0]));
    assert_eq!(
        plain[0]["tools"].as_array().unwrap().clone(),
        tools_without_declaration(&last_astra)
    );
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
    assert_eq!(
        without_input_and_tools(&plain[1]),
        without_input_and_tools(&back[0]),
        "instructions, settings and the cache affinity key stay as they were"
    );
    assert_eq!(
        tools_without_declaration(&back[0]),
        plain[1]["tools"].as_array().unwrap().clone()
    );
    assert_eq!(
        input(&plain[1])[..],
        input(&back[0])[..input(&plain[1]).len()],
        "the compacted history is sent as it was"
    );
    let usage = world.usage();
    assert_post_boundary(back, &usage[usage.len() - 2..]);
    assert_eq!(world.plain.remaining_scripts(), 0);
}
