//! A lane dragged from its lead to another root Orchestrator, over the real core and the real
//! lane ledger: a lead that is waiting is moved away from only with the person's confirmation,
//! and one that stopped at once. The drag and the drop are queued as the sidebar queues them.
use super::*;
use gui::core_client::features::lanes::{LaneIntent, LaneObserved};

const NEW_LEAD: &str = "lead-2";

/// A second root Orchestrator of the lead's project, waiting for input, and the lane in it.
async fn lane_and_new_lead(
    world: &World,
    name: &str,
) -> (runtime::lanes::LaneOpened, runtime::RunId) {
    let lane = world
        .boot
        .runtime
        .open_lane(world.lead, name, brief())
        .unwrap();
    waiting(&world.boot.runtime, lane.root_run_id).await;
    let new_lead = start_chat(&world.backend, &world.project, NEW_LEAD);
    world.model.0.notified().await;
    waiting(&world.boot.runtime, new_lead).await;
    let project_root = world._dir.path().canonicalize().unwrap();
    world
        .boot
        .storage_writer()
        .clone()
        .upsert_threads_host(&[LEAD, NEW_LEAD, lane.thread_id.as_str()].map(|thread| {
            storage::threads::ThreadUpsert {
                thread_id: thread.to_owned(),
                project_id: Some(world.project.as_str().to_owned()),
                project_root: Some(project_root.to_string_lossy().into_owned()),
                ..Default::default()
            }
        }))
        .unwrap();
    (lane, new_lead)
}

/// What the sidebar queues for a lane dragged from `LEAD` and dropped on the new lead.
fn drag_and_drop(world: &World, lane_thread: &str, new_lead: runtime::RunId) {
    let thread = ThreadId::new(lane_thread).unwrap();
    let observed = LaneObserved::Lead(ThreadId::new(LEAD).unwrap());
    let mut shared = world.shared.lock().unwrap();
    let lanes = shared.features.lanes_mut().expect("the lanes feature");
    lanes.enqueue_sidebar(LaneIntent::DragStarted {
        thread: thread.clone(),
        observed: observed.clone(),
    });
    lanes.enqueue_sidebar(LaneIntent::Drop {
        thread,
        observed,
        target: ThreadId::new(NEW_LEAD).unwrap(),
        target_root: RunId::new(new_lead.to_string()).unwrap(),
    });
}

async fn lanes_of(world: &World, id: &str, lead: &str) -> Vec<String> {
    let QueryReply::Lanes(LanesReply::Lanes(page)) = world
        .web(
            id,
            Query::Lanes(LanesQuery::ListLanes(ListLanes {
                lead_thread: ThreadId::new(lead).unwrap(),
                policy: None,
                detached: false,
                page: Default::default(),
            })),
        )
        .await
    else {
        panic!("lanes expected");
    };
    page.items
        .into_iter()
        .map(|lane| lane.lane_id.as_str().to_owned())
        .collect()
}

// Given: a lane led by a lead that waits, and another root Orchestrator
// When: the lane is dropped on the other lead, the confirmation is cancelled, and the lane is
//       dropped there again and confirmed
// Then: nothing moves until the confirmation; afterwards the ledger lists the lane under the new
//       lead only
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_of_a_waiting_lead_moves_only_when_the_person_confirms() {
    let world = start().await;
    let (lane, new_lead) = lane_and_new_lead(&world, "e2e-move-live").await;
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;

    drag_and_drop(&world, &lane.thread_id, new_lead);
    desktop.until(|d| d.shows("Move lane?")).await;
    assert_eq!(
        lanes_of(&world, "before", LEAD).await,
        std::slice::from_ref(&lane.lane_id)
    );
    desktop.click_button("Cancel").await;
    desktop.until(|d| !d.shows("Move lane?")).await;
    assert_eq!(
        lanes_of(&world, "cancelled", LEAD).await,
        std::slice::from_ref(&lane.lane_id)
    );
    assert!(lanes_of(&world, "cancelled-new", NEW_LEAD).await.is_empty());

    drag_and_drop(&world, &lane.thread_id, new_lead);
    desktop.until(|d| d.shows("Move lane?")).await;
    desktop.click_button("Move lane").await;
    desktop.until(|d| !d.shows("Move lane?")).await;
    assert!(lanes_of(&world, "moved", LEAD).await.is_empty());
    assert_eq!(
        lanes_of(&world, "moved-new", NEW_LEAD).await,
        std::slice::from_ref(&lane.lane_id)
    );
    for run in [lane.root_run_id, world.lead, new_lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

// Given: a lane whose lead the operator stopped, and another root Orchestrator
// When: the lane is dropped on the other lead
// Then: it moves at once, with no confirmation shown
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_of_a_stopped_lead_moves_without_a_confirmation() {
    let world = start().await;
    let (lane, new_lead) = lane_and_new_lead(&world, "e2e-move-stopped").await;
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;
    let mut events = world.boot.runtime.event_bus().subscribe();
    world
        .boot
        .runtime
        .stop(world.lead, runtime::StopScope::SelfOnly)
        .unwrap();
    phase_changed(&mut events, world.lead, AgentRunPhase::Stopped).await;

    drag_and_drop(&world, &lane.thread_id, new_lead);
    desktop.until(|d| !d.shows(OBJECTIVE)).await;
    assert!(!desktop.shows("Move lane?"));
    assert!(lanes_of(&world, "stopped-old", LEAD).await.is_empty());
    assert_eq!(
        lanes_of(&world, "stopped-new", NEW_LEAD).await,
        std::slice::from_ref(&lane.lane_id)
    );
    for run in [lane.root_run_id, world.lead, new_lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}
