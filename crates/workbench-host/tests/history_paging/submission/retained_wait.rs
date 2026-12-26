//! A message sent to a run restored from a retained wait: its receipt is accepted
//! before it is delivered, so there is no row until then.
use super::*;
use event_bus::AgentRunPhase;
use runtime::quiesce::{CORE_RECOVERY_SETTINGS_REFERENCE, RecoveryRecipe, ResumePolicy};
use workbench_host::areas::{Areas, workspace::WorkspaceArea};
use workbench_protocol::commands::CommandReply;
use workbench_protocol::ids::RequestId;
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{WorkspaceQuery, WorkspaceReply};
use workspace_state::{SidebarDocument, SidebarStore, ThreadRecord};

const THREAD: &str = "thread-1";

fn sidebar_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join("sidebar.json")
}

/// The shared sidebar listing the thread, which holds the archive authority.
fn write_sidebar(dir: &std::path::Path) {
    let project = workspace_state::ProjectId::new(common::project().to_string());
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(project.clone(), "repo", &dir.canonicalize().unwrap())
        .unwrap();
    document.sidebar.threads.push(ThreadRecord::new(
        workspace_state::ThreadId::new(THREAD),
        project,
        THREAD,
    ));
    document.sidebar.refresh_derived();
    let store = SidebarStore::new(sidebar_path(dir));
    let lock = store.lock().unwrap();
    store.write(&lock, &document).unwrap();
}

fn workspace(live: &Live) -> WorkspaceArea {
    WorkspaceArea::with_store(
        SidebarStore::new(sidebar_path(live.dir.path())),
        Some(live.runtime.clone()),
        vec![],
        None,
        |_| false,
    )
    .with_mirror(live.store.handle())
}

fn with_workspace(live: Live) -> Live {
    let areas = Areas {
        workspace: workspace(&live),
        ..Default::default()
    };
    Live {
        host: live.host.with_areas(areas),
        ..live
    }
}

fn set_archived(area: &WorkspaceArea, archived: bool) -> WorkspaceCommand {
    let WorkspaceReply::Families(page) = area
        .query(&WorkspaceQuery::ListFamilies(PageRequest::default()))
        .unwrap()
    else {
        panic!("families")
    };
    let family = &page.items[0];
    WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
        thread: family.key.clone(),
        archived,
        expected_family: FamilyIdentity {
            key: family.key.clone(),
            membership_epoch: family.membership_epoch,
        },
        expected_revision: family.archive_revision,
    })
}

/// Runs a wire command to its reply, including the part finished outside the host.
fn run_deferred(mut live: Live, request: &str, command: Command) -> (Live, CommandReply) {
    let (reply, deferred) = live.host.handle_request_preparing_archive(
        &SessionId::new("session").unwrap(),
        &RequestId::new(request).unwrap(),
        command,
        common::web(),
    );
    let mut deferred = deferred.expect("part of the command is finished outside the host");
    let host = Mutex::new(live.host);
    let reply = {
        // Entering spawns what the command starts without letting it take a step.
        let _executor = live.rt.enter();
        deferred.finish(&host, reply).unwrap()
    };
    live.host = host.into_inner().unwrap();
    (live, reply)
}

fn wait_until_waiting(live: &mut Live, run: runtime::RunId) {
    let run = run.to_string();
    loop {
        let event = live.rt.block_on(live.events.recv()).unwrap();
        live.bridge.handle_event(&event).unwrap();
        if let EventKind::Lifecycle(LifecycleEvent::AgentRunStateChanged { run_id, to, .. }) =
            &event.kind
            && *run_id == run
        {
            assert!(!matches!(to, AgentRunPhase::Done | AgentRunPhase::Error));
            if *to == AgentRunPhase::Waiting {
                return;
            }
        }
    }
}

fn archived_identity(
    live: &Live,
    run: runtime::RunId,
) -> storage::recovery::restart::ArchivedWaitingThread {
    storage::Database::open(&Live::config(live.dir.path()))
        .unwrap()
        .archived_waiting_thread(THREAD, &run.to_string())
        .unwrap()
        .expect("an archived thread of the waiting run")
}

/// Stops the core at the wait, archives the thread and saves what a planned restart
/// hands over.
fn hand_over_archived_wait(live: &mut Live, run: runtime::RunId) {
    let runtime = live.runtime.clone();
    runtime.request_quiesce();
    let fence = live.rt.block_on(async {
        runtime.wait_quiesced().await.unwrap();
        let fence = runtime.fence_dispatch_restart().await.unwrap();
        runtime.drain_dispatch_tails(&fence).await.unwrap();
        fence
    });
    live.published();
    let area = workspace(live);
    let archive = set_archived(&area, true);
    area.command(archive, &workbench_host::provenance::local_desktop())
        .unwrap();
    let thread = archived_identity(live, run);
    let records = runtime
        .capture_recovery_records(
            &fence,
            &BTreeMap::from([(
                run,
                RecoveryRecipe {
                    settings_reference: CORE_RECOVERY_SETTINGS_REFERENCE.into(),
                    policy: ResumePolicy::CoreOwnedArchivedWaiting { thread },
                    goal_id: None,
                    lane: None,
                    descriptor: None,
                },
            )]),
        )
        .unwrap();
    runtime.save_recovery_graph("retained", &records).unwrap();
}

/// What the successor core does with an archived wait at start: it keeps it passive.
fn retain(live: &Live, run: runtime::RunId) {
    live.runtime.install_planned_recovery_fixture().unwrap();
    let plan = live.runtime.recovery_plan().unwrap();
    assert_eq!(plan.components.len(), 1, "{plan:?}");
    let manifest = &plan.components[0].manifest_id;
    let reservation = live.runtime.reserve_automatic_activation(manifest).unwrap();
    let thread = archived_identity(live, run);
    assert!(
        live.runtime
            .retain_planned_archived_waiting(manifest, &reservation, thread)
            .unwrap()
    );
}

#[test]
fn a_follow_up_to_a_retained_wait_is_a_row_only_once_delivered() {
    let live = Live::new();
    write_sidebar(live.dir.path());
    let mut live = with_workspace(live);
    let run = live.send(common::send(THREAD, "sub-1", "hello"));
    let release = live.next_request(run);
    live.runtime
        .request_user_question(run, "Unanswered choice".into(), vec![], false)
        .unwrap();
    live.wait_next.store(true, Ordering::SeqCst);
    release.send(()).unwrap();
    wait_until_waiting(&mut live, run);
    hand_over_archived_wait(&mut live, run);

    let live = with_workspace(live.restarted());
    retain(&live, run);
    assert!(live.runtime.is_retained_waiting(run));
    let unarchive = Command::Workspace(set_archived(&workspace(&live), false));
    let (live, _) = run_deferred(live, "unarchive", unarchive);
    assert!(
        live.runtime.is_retained_waiting(run),
        "unarchiving alone does not wake the run"
    );

    let send = Command::Conversation(ConversationCommand::SendChat(common::send(
        THREAD,
        "sub-2",
        "one more thing",
    )));
    let (mut live, reply) = run_deferred(live, "send", send);
    assert_eq!(
        reply.run_id.map(|id| id.as_str().to_owned()),
        Some(run.to_string())
    );
    // The run has not taken a step yet: the message is accepted, and is no row.
    let receipts = live.runtime.host_input_receipts(&["sub-2".into()]).unwrap();
    assert_eq!(receipts[0].status, storage::HostInputStatus::Accepted);
    let before = live.published();
    assert_eq!(
        committed(&before, "one more thing"),
        Vec::<Option<&str>>::new()
    );
    let rows = live.rows(THREAD);
    assert_eq!(named(&rows, "one more thing"), Vec::<Option<String>>::new());
    assert!(rows.iter().all(|m| submission(m) != Some("sub-2")));

    let _request = live.next_request(run);
    let after = live.published();
    assert_eq!(committed(&after, "one more thing"), [Some("sub-2")]);
    assert_eq!(
        named(&live.rows(THREAD), "one more thing"),
        [Some("sub-2".to_owned())]
    );
}
