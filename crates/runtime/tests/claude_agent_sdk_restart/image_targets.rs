//! #1956: a run restored from its saved descriptor by a core of the same build keeps the
//! delegation offer it started with, although the new core's settings would offer more. The
//! SDK session resumes with the catalog it was sent, with no boundary.
use super::*;

const BUILD: &str = "image-targets-build";

/// The profile's model accepting images or not; the looker is on the same route as the worker.
fn images(config: &mut config::Config, accepted: bool) {
    config.providers.get_mut(PROFILE).unwrap().models[0].image_input = Some(accepted);
    let worker = config.routing.routes["worker"].clone();
    config
        .routing
        .routes
        .insert("multimodal_looker".into(), worker);
}

fn assert_offers_neither(request: &Recorded) {
    let catalog = catalog(request);
    let delegate = catalog
        .iter()
        .find(|tool| tool["name"] == "mcp__evorch__delegate")
        .expect("delegate is in the catalog");
    let branches = delegate["input_schema"]["properties"]["target"]["anyOf"]
        .as_array()
        .unwrap();
    for branch in branches {
        let role = branch["properties"]["role"]["const"].as_str().unwrap();
        assert!(!role.contains("multimodal"), "{role}");
    }
    let worker = branches
        .iter()
        .find(|branch| branch["properties"]["role"]["const"] == "worker")
        .unwrap();
    let category = &worker["properties"]["category"];
    assert!(
        !category["enum"]
            .as_array()
            .unwrap()
            .contains(&json!("visual"))
    );
    assert!(
        !category["description"]
            .as_str()
            .unwrap()
            .contains("visual: ")
    );
}

// Given: a chat on the SDK backend whose model accepts no images, so it was offered neither the
//        looker nor `visual`, with a tool call in its history, stopped cleanly
// When: a core of the same build whose settings would offer both restores it from its
//       descriptor, and it takes two turns
// Then: the same session resumes with the catalog it was sent (wire, MCP listing and host
//       input), the history and its call/result pairing stay, nothing runs again, and the next
//       turn reuses the prefix
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_run_keeps_the_delegation_offer_it_started_with() {
    let rig = Rig::start_observing_mcp_configured(|config| images(config, false))
        .await
        .with_storage();
    rig.runtime.set_running_build_for_fixture(BUILD).unwrap();
    let mut events = rig.bus.subscribe();
    let run = rig.chat_as(Role::Orchestrator, "sdk-image-targets", "first question");
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    let read = format!(r#"read it [call-tool:{READ}:{{"path":"a.txt"}}]"#);
    turn_of(&rig, &mut events, run, &read).await;
    assert_eq!(rig.executed.count(), 1);
    let sent = rig.mock.requests().len();
    let original = rig.mock.requests().last().unwrap().clone();
    assert_offers_neither(&original);
    let copy = rig.copy_of(run).expect("the run's record");
    let binding = binding_of(&copy);
    let listed = mcp_lists(&copy);
    let host = host_input_of(&rig.runtime, run);
    retire_cleanly!(rig.runtime, rig);
    rig.restart_sdk_host();

    let process = rig.next_process_custom(vec![], |config| images(config, true));
    process
        .runtime
        .set_running_build_for_fixture(BUILD)
        .unwrap();
    let mut events = process.bus.subscribe();
    process.runtime.resume_chat(run, run_config()).unwrap();
    until_phase(&mut events, run, AgentRunPhase::Waiting).await;
    turn(&process, &mut events, run, "after the restart").await;
    let restored_host = host_input(&process, run);
    turn(&process, &mut events, run, "the next normal turn").await;

    let requests = rig.mock.requests();
    assert_eq!(requests.len(), sent + 2);
    let (after, next) = (&requests[sent], &requests[sent + 1]);
    assert_eq!(catalog(after), catalog(&original));
    assert_eq!(catalog(next), catalog(&original));
    assert_eq!(restored_host.request.tools, host.request.tools);
    let messages = host.request.messages.len();
    assert_eq!(
        restored_host.request.messages[..messages],
        host.request.messages[..]
    );
    let relisted = mcp_lists(&copy);
    assert_eq!(relisted.len(), listed.len() + 1);
    assert_eq!(relisted.last(), listed.last());
    let resumed = binding_of(&copy);
    assert_eq!(resumed["session_id"], binding["session_id"]);
    assert_eq!(resumed["catalog_digest"], binding["catalog_digest"]);
    let instructions = instruction_blocks(&original);
    assert_eq!(
        host_continuity_broken_with(&original, after, &instructions),
        None
    );
    assert_eq!(after.message_count, original.message_count + 2);
    assert_eq!(pairing(after), pairing(&original));
    assert_eq!(rig.executed.count(), 1, "the call was not run again");
    assert_eq!(
        host_continuity_broken_with(after, next, &instructions),
        None
    );
    assert!(
        reuses_previous_input(after, next),
        "the next turn reused {} of {} input bytes",
        next.cached_bytes,
        after.prompt_bytes
    );

    process
        .runtime
        .stop(run, runtime::StopScope::SelfOnly)
        .unwrap();
    until_phase(&mut events, run, AgentRunPhase::Stopped).await;
    rig.settle().await;
}
