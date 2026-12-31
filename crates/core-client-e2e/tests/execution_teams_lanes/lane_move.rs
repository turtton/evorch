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

/// The ledger's own row of the lane: its lead and management revision, read where no lane list
/// is asked (a lane whose records are damaged cannot be listed).
fn lane_row(world: &World, lane_id: &str) -> (Option<String>, i64, String) {
    let db = rusqlite::Connection::open_with_flags(
        world
            ._dir
            .path()
            .canonicalize()
            .unwrap()
            .join("evorch-events.db"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    db.query_row(
        "SELECT lead_thread_id, management_revision, policy FROM lanes WHERE lane_id=?1",
        [lane_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn detach_lane(world: &World, id: &str, lane_id: &str) {
    let ReplyPayload::Command(_) = request(
        &world.backend,
        id,
        RequestBody::Command(Command::Lanes(
            workbench_protocol::namespaces::LanesCommand::ManageLane(
                workbench_protocol::lane_management::ManageLane {
                    request: workbench_protocol::lane_management::LaneManagementRequest {
                        operation_id:
                            workbench_protocol::lane_management::LaneManagementOperationId::new(id)
                                .unwrap(),
                        lane_id: workbench_protocol::lane_attention::LaneId::new(lane_id).unwrap(),
                        expected_management_revision: workbench_protocol::wire::Revision(1),
                        action: workbench_protocol::lane_management::LaneManagementAction::Detach,
                    },
                    expected_family_revision: None,
                },
            ),
        )),
    ) else {
        panic!("expected a command reply");
    };
}

// Given: a lane its lead detached, and another root Orchestrator
// When: the detached lane is dropped on the other lead
// Then: it is attached to it in one step, under the policy it had before it was detached (the
//       Reattach button alone would have used a summary policy)
#[tokio::test(flavor = "multi_thread")]
async fn a_detached_lane_dropped_on_a_lead_is_attached_under_its_earlier_policy() {
    let world = start().await;
    let (lane, new_lead) = lane_and_new_lead(&world, "e2e-move-detached").await;
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;
    detach_lane(&world, "e2e-detach-drag", &lane.lane_id);
    let detached = format!("Detached: {OBJECTIVE}");
    desktop.unfold_detached().await;
    desktop.until(|d| d.shows(&detached)).await;
    assert_eq!(lane_row(&world, &lane.lane_id).0, None);

    {
        let thread = ThreadId::new(&lane.thread_id).unwrap();
        let mut shared = world.shared.lock().unwrap();
        let lanes = shared.features.lanes_mut().expect("the lanes feature");
        lanes.enqueue_sidebar(LaneIntent::DragStarted {
            thread: thread.clone(),
            observed: LaneObserved::Detached,
        });
        lanes.enqueue_sidebar(LaneIntent::Drop {
            thread,
            observed: LaneObserved::Detached,
            target: ThreadId::new(NEW_LEAD).unwrap(),
            target_root: RunId::new(new_lead.to_string()).unwrap(),
        });
    }
    desktop.until(|d| !d.shows(&detached)).await;
    let (lead, _, policy) = lane_row(&world, &lane.lane_id);
    assert_eq!(lead.as_deref(), Some(NEW_LEAD));
    assert_eq!(
        policy, "attached",
        "the policy it had before it was detached"
    );
    for run in [lane.root_run_id, world.lead, new_lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

// Given: a lane its lead detached after the lane was picked up in the sidebar
// When: it is dropped on another lead as a lane that still had its lead
// Then: nothing is sent, the person is told the management changed, and the lane stays detached
#[tokio::test(flavor = "multi_thread")]
async fn a_drag_of_a_lane_whose_management_changed_moves_nothing_and_says_so() {
    let world = start().await;
    let (lane, new_lead) = lane_and_new_lead(&world, "e2e-move-stale").await;
    let mut desktop = world.desktop();
    desktop.select(LEAD);
    desktop.until(|d| d.shows(OBJECTIVE)).await;
    detach_lane(&world, "e2e-detach-stale", &lane.lane_id);
    let detached = format!("Detached: {OBJECTIVE}");
    desktop.unfold_detached().await;
    desktop.until(|d| d.shows(&detached)).await;

    drag_and_drop(&world, &lane.thread_id, new_lead);
    desktop
        .until(|d| d.shows_part("Lane management changed; refresh and drag again."))
        .await;
    let (lead, revision, _) = lane_row(&world, &lane.lane_id);
    assert_eq!(lead, None);
    assert_eq!(revision, 2, "only the detach changed the lane");
    for run in [lane.root_run_id, world.lead, new_lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}

// Given: a lane whose latest report cannot be read, and a second lane that is sound
// When: each is dragged to another lead and the person confirms the move
// Then: the damaged lane is not moved and the screen says why (and keeps saying it while the
//       lane list fails to load); the sound lane moves
#[tokio::test(flavor = "multi_thread")]
async fn a_lane_with_an_unreadable_report_is_refused_in_words_and_another_lane_still_moves() {
    let world = start().await;
    let (lane, new_lead) = lane_and_new_lead(&world, "e2e-move-damaged").await;
    let sound = world
        .boot
        .runtime
        .open_lane(world.lead, "e2e-move-sound", brief_of("sound lane"))
        .unwrap();
    waiting(&world.boot.runtime, sound.root_run_id).await;
    let project_root = world._dir.path().canonicalize().unwrap();
    world
        .boot
        .storage_writer()
        .clone()
        .upsert_threads_host(&[storage::threads::ThreadUpsert {
            thread_id: sound.thread_id.clone(),
            project_id: Some(world.project.as_str().to_owned()),
            project_root: Some(project_root.to_string_lossy().into_owned()),
            ..Default::default()
        }])
        .unwrap();
    // Reports are immutable, so a report that cannot be read can only be written that way.
    {
        let db = rusqlite::Connection::open(project_root.join("evorch-events.db")).unwrap();
        db.execute(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) SELECT lane_id,1,management_revision,brief_revision,'working','s','not json',0,'[]','lane_agent',4 FROM lanes WHERE lane_id=?1",
            [&lane.lane_id],
        )
        .unwrap();
        db.execute(
            "UPDATE lanes SET latest_report_seq=1 WHERE lane_id=?1",
            [&lane.lane_id],
        )
        .unwrap();
    }
    let mut desktop = world.desktop();
    desktop.select(LEAD);

    drag_and_drop(&world, &lane.thread_id, new_lead);
    desktop.until(|d| d.shows("Move lane?")).await;
    desktop.click_button("Move lane").await;
    desktop.until(|d| d.shows_part("was not moved")).await;
    assert_eq!(
        lane_row(&world, &lane.lane_id).0.as_deref(),
        Some(LEAD),
        "nothing changed"
    );

    drag_and_drop(&world, &sound.thread_id, new_lead);
    desktop.until(|d| d.shows("Move lane?")).await;
    desktop.click_button("Move lane").await;
    desktop
        .until(|_| lane_row(&world, &sound.lane_id).0.as_deref() == Some(NEW_LEAD))
        .await;
    assert_eq!(lane_row(&world, &lane.lane_id).0.as_deref(), Some(LEAD));
    for run in [lane.root_run_id, sound.root_run_id, world.lead, new_lead] {
        let _ = world.boot.runtime.cancel(run);
    }
}
