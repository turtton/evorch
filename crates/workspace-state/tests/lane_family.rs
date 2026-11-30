//! A lane's place in the sidebar follows its current management in the ledger, never
//! its origin or a stale saved copy (ADR 0044 §10, §15).

use std::collections::BTreeMap;

use tempfile::TempDir;
use workspace_state::{
    LaneLink, LanePolicy, ProjectId, SidebarState, ThreadId, ThreadRecord, ThreadRunPhase,
};

fn id(name: &str) -> ThreadId {
    ThreadId::new(name)
}

fn link(lead: Option<&str>, policy: LanePolicy, revision: u64) -> LaneLink {
    LaneLink {
        close_archive: None,
        detached_since_management_revision: (policy == LanePolicy::Detached).then_some(revision),
        lane_id: "lane-1".into(),
        origin_thread_id: id("lead"),
        lead_thread_id: lead.map(id),
        policy,
        management_revision: revision,
    }
}

/// A lead, one ordinary thread and the thread of a lane opened by the lead.
fn sidebar(dir: &TempDir) -> SidebarState {
    let project = ProjectId::new("project");
    let mut sidebar = SidebarState::default();
    sidebar
        .add_project(project.clone(), "Project", dir.path())
        .expect("project must be added");
    for name in ["lead", "other", "lane"] {
        sidebar
            .create_thread(id(name), project.clone(), name)
            .expect("thread must be created");
    }
    sidebar
}

fn lane_of<'a>(sidebar: &'a SidebarState, name: &str) -> &'a ThreadRecord {
    sidebar
        .threads
        .iter()
        .find(|thread| thread.id == id(name))
        .expect("thread must exist")
}

#[test]
fn close_overlay_composes_with_manual_archive_and_persists_its_independent_revision() {
    for manual_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut sidebar = sidebar(&dir);
        let managed = link(Some("lead"), LanePolicy::Attached, 1);
        sidebar
            .apply_lane_link(&id("lane"), managed.clone())
            .unwrap();
        sidebar
            .apply_lane_link(
                &id("other"),
                LaneLink {
                    lane_id: "sibling".into(),
                    ..managed.clone()
                },
            )
            .unwrap();
        for (child, parent) in [("child", "lane"), ("grandchild", "child")] {
            sidebar
                .create_thread(id(child), ProjectId::new("project"), child)
                .unwrap();
            sidebar
                .threads
                .iter_mut()
                .find(|t| t.id == id(child))
                .unwrap()
                .parent_thread_id = Some(id(parent));
        }
        sidebar.set_family_pinned(&id("lead"), true).unwrap();
        if manual_first {
            sidebar.set_family_archived(&id("lead"), true, 7).unwrap();
        }
        let family = sidebar.resolve_states();
        let reason = workspace_state::LaneCloseArchive {
            close_id: "close".into(),
            at_ns: 11_000_000_456,
        };
        sidebar
            .apply_lane_link(
                &id("lane"),
                LaneLink {
                    close_archive: Some(reason),
                    ..managed.clone()
                },
            )
            .unwrap();
        sidebar
            .settle_effective_archive(&|id| u64::from(id == &ThreadId::new("grandchild")) * 12)
            .unwrap();
        assert_eq!(sidebar.resolve_states(), family);
        let effective = sidebar.resolve_effective_states();
        for name in ["lane", "child", "grandchild"] {
            let state = &effective[&id(name)];
            // The lead's family pin is not projected onto an archived thread.
            assert!(state.archived && !state.pinned);
            assert_eq!(state.archived_at, Some(if manual_first { 7 } else { 11 }));
        }
        assert_eq!(effective[&id("lead")], family[&id("lead")]);
        assert_eq!(effective[&id("other")], family[&id("other")]);
        assert!(effective[&id("grandchild")].archive_revision >= 12);
        let before = lane_of(&sidebar, "lane").effective_archive.clone().unwrap();

        // Store format v2 retains the precise timestamp and independent floor.
        sidebar.validate().unwrap();
        let mut sidebar: SidebarState =
            serde_json::from_slice(&serde_json::to_vec(&sidebar).unwrap()).unwrap();
        sidebar.settle_loaded();
        sidebar.settle_effective_archive(&|_| 0).unwrap();
        assert_eq!(
            lane_of(&sidebar, "lane").effective_archive.as_ref(),
            Some(&before)
        );
        if manual_first {
            sidebar.apply_lane_link(&id("lane"), managed).unwrap();
            sidebar.settle_effective_archive(&|_| 0).unwrap();
            assert_eq!(
                lane_of(&sidebar, "lane").effective_archive.as_ref(),
                Some(&before)
            );
            sidebar.set_family_archived(&id("lead"), false, 12).unwrap();
        } else {
            sidebar.set_family_archived(&id("lead"), true, 12).unwrap();
            sidebar.settle_effective_archive(&|_| 0).unwrap();
            sidebar.set_family_archived(&id("lead"), false, 13).unwrap();
            sidebar.settle_effective_archive(&|_| 0).unwrap();
            assert_eq!(
                lane_of(&sidebar, "lane").effective_archive.as_ref(),
                Some(&before)
            );
            sidebar.apply_lane_link(&id("lane"), managed).unwrap();
        }
        sidebar.settle_effective_archive(&|_| 20).unwrap();
        for name in ["lane", "child", "grandchild"] {
            let restored = lane_of(&sidebar, name).effective_archive.as_ref().unwrap();
            assert!(!restored.archived && restored.at_ns.is_none());
            assert!(restored.revision > 20);
        }
        assert_eq!(sidebar.resolve_states()[&id("lead")].archive_revision, 2);
    }
}

#[test]
fn a_managed_lane_joins_the_family_of_its_lead_and_follows_its_pin_and_archive() {
    // Given: an attached lane of the lead
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Attached, 1))
        .unwrap();

    // When: the lead's family is pinned
    sidebar.set_family_pinned(&id("lead"), true).unwrap();

    // Then: the lane belongs to that family and reads its pin
    assert_eq!(sidebar.family_key(&id("lane")).unwrap(), id("lead"));
    assert!(lane_of(&sidebar, "lane").pinned && !lane_of(&sidebar, "lane").archived);

    // When: the family is archived, which drops the pin
    sidebar.set_family_archived(&id("lead"), true, 100).unwrap();

    // Then: the lane reads the archive and no pin
    let lane = lane_of(&sidebar, "lane");
    assert!(lane.archived && !lane.pinned);
    assert!(!lane_of(&sidebar, "other").archived);
}

#[test]
fn a_detached_lane_is_its_own_family_and_a_lead_archive_does_not_reach_it() {
    // Given: a lane that starts detached, whose origin is the lead
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 1))
        .unwrap();

    // When: the lead's family is archived
    sidebar.set_family_archived(&id("lead"), true, 100).unwrap();

    // Then: the lane is a top-level family of its own and stays active
    assert_eq!(sidebar.family_key(&id("lane")).unwrap(), id("lane"));
    assert!(!lane_of(&sidebar, "lane").archived);
    assert_eq!(sidebar.family_members(&id("lane")), vec![id("lane")]);

    // And: it can be pinned and archived alone without touching the lead
    sidebar.set_family_pinned(&id("lane"), true).unwrap();
    assert!(lane_of(&sidebar, "lane").pinned);
    assert!(!lane_of(&sidebar, "lead").pinned);
}

#[test]
fn summary_lanes_nest_like_attached_ones() {
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Summary, 1))
        .unwrap();

    let index = workspace_state::LineageIndex::new(&sidebar.threads);
    assert_eq!(index.display_parent(&id("lane")), Some(&id("lead")));
    assert_eq!(
        index
            .children(&id("lead"))
            .map(|t| t.id.clone())
            .collect::<Vec<_>>(),
        vec![id("lane")]
    );
}

#[test]
fn the_origin_is_not_a_family_relation() {
    // Given: a lane detached from the lead that opened it
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 1))
        .unwrap();

    // Then: it keeps the origin for reference but hangs under nothing
    let lane = lane_of(&sidebar, "lane");
    assert_eq!(lane.lane.as_ref().unwrap().origin_thread_id, id("lead"));
    assert_eq!(lane.tree_parent(), None);
    assert_eq!(lane.parent_thread_id, None);
}

#[test]
fn an_older_ledger_revision_never_restores_a_ended_management() {
    // Given: a lane detached at revision 2
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 2))
        .unwrap();

    // When: a late event or an old scan brings revision 1 (attached)
    let changed = sidebar
        .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Attached, 1))
        .unwrap();

    // Then: nothing changes
    assert!(!changed);
    assert_eq!(sidebar.family_key(&id("lane")).unwrap(), id("lane"));
}

#[test]
fn a_thread_cannot_become_a_second_lane() {
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Attached, 1))
        .unwrap();
    let mut other = link(Some("lead"), LanePolicy::Attached, 5);
    other.lane_id = "lane-2".into();

    assert!(sidebar.apply_lane_link(&id("lane"), other).is_err());
    assert!(
        sidebar
            .apply_lane_link(&id("missing"), link(None, LanePolicy::Detached, 1))
            .is_err()
    );
}

#[test]
fn a_managed_lane_sorts_by_its_activity_not_by_a_running_run() {
    // Given: two attached lanes of one lead; the older one has a running run
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    let project = ProjectId::new("project");
    for name in ["lane-old", "lane-new"] {
        sidebar
            .create_thread(id(name), project.clone(), name)
            .unwrap();
    }
    for (name, at, lane_id) in [("lane-old", 10, "a"), ("lane-new", 20, "b")] {
        let mut lane = link(Some("lead"), LanePolicy::Attached, 1);
        lane.lane_id = lane_id.into();
        sidebar.apply_lane_link(&id(name), lane).unwrap();
        let thread = sidebar
            .threads
            .iter_mut()
            .find(|t| t.id == id(name))
            .unwrap();
        thread.updated_at = at;
        thread.created_at = at;
        thread.run_ids = vec![format!("run-{name}")];
    }
    let phases = BTreeMap::from([("run-lane-old".to_owned(), ThreadRunPhase::Running)]);

    // When: the project's threads are ordered
    let (main, _) =
        ThreadRecord::partition_for_project(&sidebar.threads, &ProjectId::new("project"), &phases);

    // Then: lanes of the lead are ordered by latest activity (newest first)
    let order: Vec<_> = main
        .iter()
        .filter(|t| t.is_managed_lane())
        .map(|t| t.id.to_string())
        .collect();
    assert_eq!(order, ["lane-new", "lane-old"]);
}

#[test]
fn the_lane_projection_survives_saving_and_loading_the_sidebar() {
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    sidebar
        .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Summary, 3))
        .unwrap();

    let json = workspace_state::sidebar_to_json(&sidebar).unwrap();
    let loaded = workspace_state::sidebar_from_json(&json).unwrap();

    let lane = lane_of(&loaded, "lane").lane.clone().unwrap();
    assert_eq!(lane, link(Some("lead"), LanePolicy::Summary, 3));
    assert_eq!(loaded.family_key(&id("lane")).unwrap(), id("lead"));
}

#[test]
fn each_detach_resets_state_but_a_repeated_link_keeps_edits_in_the_same_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let mut current = sidebar(&dir);
    current
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 2))
        .unwrap();
    current.set_family_pinned(&id("lane"), true).unwrap();
    current.set_family_archived(&id("lane"), true, 100).unwrap();
    current
        .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Summary, 3))
        .unwrap();
    assert!(!lane_of(&current, "lane").pinned);
    assert!(!lane_of(&current, "lane").archived);
    current.set_family_pinned(&id("lead"), true).unwrap();
    current.set_family_archived(&id("lead"), true, 200).unwrap();
    current
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 4))
        .unwrap();
    assert!(!lane_of(&current, "lane").pinned);
    assert!(!lane_of(&current, "lane").archived);
    current.set_family_pinned(&id("lane"), true).unwrap();
    current.set_family_archived(&id("lane"), true, 300).unwrap();
    current
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 4))
        .unwrap();
    let reloaded =
        workspace_state::sidebar_from_json(&workspace_state::sidebar_to_json(&current).unwrap())
            .unwrap();
    assert!(!lane_of(&reloaded, "lane").pinned);
    assert!(lane_of(&reloaded, "lane").archived);
    assert_eq!(lane_of(&reloaded, "lane").archived_at, Some(300));
    current
        .apply_lane_link(&id("lane"), link(Some("other"), LanePolicy::Summary, 5))
        .unwrap();
    assert_eq!(current.family_key(&id("lane")).unwrap(), id("other"));
    assert!(!lane_of(&current, "lane").pinned);
    assert!(!lane_of(&current, "lane").archived);
}

#[test]
fn drops_are_typed_and_rejected_for_each_invalid_destination_and_family_state() {
    use workspace_state::{
        ThreadChatRole,
        lane_management::{LaneDropError, LaneDropIntent},
    };
    let dir = tempfile::tempdir().unwrap();
    let mut state = sidebar(&dir);
    state
        .apply_lane_link(&id("lane"), link(None, LanePolicy::Detached, 2))
        .unwrap();
    let lead = state
        .threads
        .iter_mut()
        .find(|t| t.id == id("lead"))
        .unwrap();
    lead.chat_role = Some(ThreadChatRole::Orchestrator);
    lead.root_run_id = Some("lead-root".into());
    let intent = LaneDropIntent {
        source: state.lane_drag_intent(&id("lane")).unwrap(),
        target_thread_id: id("lead"),
        expected_lead_root_run_id: Some("lead-root".into()),
    };
    assert_eq!(state.validate_lane_drop(&intent), Ok(()));
    for expected in [
        LaneDropError::Child,
        LaneDropError::Worker,
        LaneDropError::LaneRoot,
        LaneDropError::DifferentProject,
        LaneDropError::ReplacedRoot,
        LaneDropError::Pinned,
        LaneDropError::Archived,
        LaneDropError::StaleFamily,
        LaneDropError::StaleManagement,
    ] {
        let mut changed = state.clone();
        let lead = changed
            .threads
            .iter_mut()
            .find(|t| t.id == id("lead"))
            .unwrap();
        match expected {
            LaneDropError::Child => lead.parent_thread_id = Some(id("other")),
            LaneDropError::Worker => lead.chat_role = Some(ThreadChatRole::Worker),
            LaneDropError::LaneRoot => {
                lead.lane = Some(LaneLink {
                    lane_id: "another".into(),
                    ..link(None, LanePolicy::Detached, 1)
                })
            }
            LaneDropError::DifferentProject => lead.project_id = ProjectId::new("another-project"),
            LaneDropError::ReplacedRoot => lead.root_run_id = Some("replacement".into()),
            LaneDropError::Pinned => {
                changed.set_family_pinned(&id("lane"), true).unwrap();
            }
            LaneDropError::Archived => {
                changed.set_family_archived(&id("lane"), true, 100).unwrap();
            }
            LaneDropError::StaleFamily => {
                changed.set_family_pinned(&id("lane"), true).unwrap();
                changed.set_family_pinned(&id("lane"), false).unwrap();
            }
            LaneDropError::StaleManagement => {
                changed
                    .apply_lane_link(&id("lane"), link(Some("lead"), LanePolicy::Summary, 3))
                    .unwrap();
            }
            _ => unreachable!(),
        }
        assert_eq!(changed.validate_lane_drop(&intent), Err(expected));
        assert!(!expected.to_string().is_empty());
    }
}

#[test]
fn a_closed_lane_does_not_carry_its_leads_pin_and_gets_it_back_when_reopened() {
    // Given: a pinned lead with an attached lane, and a close that archives the lane
    let dir = tempfile::tempdir().unwrap();
    let mut sidebar = sidebar(&dir);
    let managed = link(Some("lead"), LanePolicy::Attached, 1);
    sidebar
        .apply_lane_link(&id("lane"), managed.clone())
        .unwrap();
    sidebar.set_family_pinned(&id("lead"), true).unwrap();
    let closed = LaneLink {
        close_archive: Some(workspace_state::LaneCloseArchive {
            close_id: "close".into(),
            at_ns: 11_000_000_456,
        }),
        ..managed.clone()
    };
    sidebar.apply_lane_link(&id("lane"), closed).unwrap();

    // When: the close is settled
    sidebar.settle_effective_archive(&|_| 0).unwrap();

    // Then: the lane is archived and not pinned; the lead's family keeps its pin
    let family = sidebar.resolve_states();
    let effective = sidebar.resolve_effective_states();
    assert!(family[&id("lane")].pinned && !family[&id("lane")].archived);
    assert!(effective[&id("lane")].archived && !effective[&id("lane")].pinned);
    assert!(lane_of(&sidebar, "lane").archived && !lane_of(&sidebar, "lane").pinned);
    assert!(lane_of(&sidebar, "lead").pinned && !lane_of(&sidebar, "lead").archived);
    // And: the projected pin series moved past the family's, so the drop is not ignored
    let dropped = effective[&id("lane")].pin_revision;
    assert!(dropped > family[&id("lane")].pin_revision);
    assert_eq!(
        effective[&id("lead")].pin_revision,
        family[&id("lead")].pin_revision
    );
    // And: reading that projection back raises nothing
    let projected =
        |thread: &ThreadId| (0, sidebar.resolve_effective_states()[thread].pin_revision);
    assert_eq!(sidebar.clone().raise_family_revisions(&projected, false), 0);

    // When: the lane is reopened (the close is no longer current)
    sidebar.apply_lane_link(&id("lane"), managed).unwrap();
    sidebar.settle_effective_archive(&|_| 0).unwrap();

    // Then: the pin comes back on a newer series than the one that dropped it
    let reopened = sidebar.resolve_effective_states();
    assert!(!reopened[&id("lane")].archived && reopened[&id("lane")].pinned);
    assert!(reopened[&id("lane")].pin_revision > dropped);
    assert!(lane_of(&sidebar, "lane").pinned && !lane_of(&sidebar, "lane").archived);
}
