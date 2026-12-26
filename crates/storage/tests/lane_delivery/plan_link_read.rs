//! The links a plan read reports: the leaves an active link of the plan's owner follows now.
//! A link whose lane the owner no longer manages under the relation it was made for is left
//! out before any sync ran, and a damaged row hides only its own link.
use super::*;
use rusqlite::types::Value as SqlValue;
use storage::conversation_plan::{CurrentPlanLink, ProjectionGuard};
use storage::lane_management::{LaneMoveFence, ManagedLanePolicy};

type Links = Vec<(String, CurrentPlanLink)>;

fn lane_link(lane: &str) -> CurrentPlanLink {
    CurrentPlanLink::Lane {
        lane_id: lane.into(),
    }
}

fn run_link(run: &str) -> CurrentPlanLink {
    CurrentPlanLink::Delegate { run_id: run.into() }
}

/// The current links of `owner`'s plan as the tree read and the summary read report them
/// (they must agree), sorted by leaf, and how many rows they left out.
fn read(f: &Fixture, owner: &str) -> (Links, u32) {
    let tree = f
        .h()
        .conversation_plan_tree_with_links(owner, None, Some(100))
        .unwrap();
    let summary = f.h().conversation_plan_summary_with_links(owner).unwrap();
    assert_eq!(tree.links, summary.links);
    let mut links: Links = tree
        .links
        .value
        .into_iter()
        .map(|link| (link.task_id, link.link))
        .collect();
    links.sort_by(|a, b| a.0.cmp(&b.0));
    (links, tree.links.skipped)
}

fn linked_lane(f: &Fixture, n: u32) -> String {
    let linked = f
        .h()
        .create_lane_with_plan_link(new_lane(n, LanePolicy::Attached), link_request(None))
        .unwrap();
    match linked.applied.unwrap().link {
        Some(PlanLinkOutcome::Bound { task_id, .. }) => task_id,
        other => panic!("{other:?}"),
    }
}

fn add_leaf(f: &Fixture, title: &str) -> String {
    let revision = revision(f);
    let applied = f
        .h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: revision,
            source_run_id: None,
            operations: vec![PlanOperation::Add {
                client_ref: "leaf".into(),
                parent: None,
                position: None,
                title: title.into(),
                description: None,
                weight: None,
                status: None,
            }],
        })
        .unwrap();
    applied.created[0].1.clone()
}

fn follow_run(f: &Fixture, task: &str, run: &str) {
    f.h()
        .bind_conversation_plan_link(PlanLinkBind {
            thread_id: OWNER.into(),
            source: PlanLinkSource {
                kind: PlanLinkKind::Delegate,
                source_id: run.into(),
                parent_run_id: None,
                generation: 0,
            },
            target: PlanLinkTarget::Existing {
                task_id: task.into(),
            },
            initial_status: PlanTaskStatus::Pending,
            stamp: 0,
        })
        .unwrap();
}

fn manage_lane(f: &Fixture, n: u32, revision: u64, action: LaneManagementAction) {
    f.h()
        .apply_lane_management_transition(
            LaneManagementRequest {
                operation_id: format!("read-manage-{n}-{revision}"),
                lane_id: format!("lane-{n}"),
                expected_management_revision: revision,
                action,
            },
            LaneManagementActor::User,
            Some(LaneAttachGuard {
                pinned: false,
                archived: false,
            }),
            40,
        )
        .unwrap();
}

fn receipt(f: &Fixture, lane: &str, id: &str, request: SqlValue) {
    f.sql()
        .execute(
            "INSERT INTO lane_management_receipts(operation_id, lane_id, request_json, \
             actor_json, result_json, created_at_ns) VALUES (?1, ?2, ?3, '{}', '{}', 1)",
            rusqlite::params![id, lane, request],
        )
        .unwrap();
}

#[test]
fn a_read_reports_current_leaf_links_and_a_damaged_row_hides_only_itself() {
    let f = Fixture::new();
    lead_thread(&f);
    // Delegate targets a, b, f and g, and a parent p with a child e.
    let revision0 = revision(&f);
    let operations = ["a", "b", "f", "g", "p"]
        .iter()
        .map(|name| PlanOperation::Add {
            client_ref: (*name).into(),
            parent: None,
            position: None,
            title: (*name).into(),
            description: None,
            weight: None,
            status: None,
        })
        .chain([PlanOperation::Add {
            client_ref: "e".into(),
            parent: Some(TaskRef::Ref("p".into())),
            position: None,
            title: "e".into(),
            description: None,
            weight: None,
            status: None,
        }])
        .collect();
    let applied = f
        .h()
        .update_conversation_plan(PlanUpdate {
            thread_id: OWNER.into(),
            expected_revision: revision0,
            source_run_id: None,
            operations,
        })
        .unwrap();
    let id = |name: &str| {
        applied
            .created
            .iter()
            .find(|(client, _)| client == name)
            .unwrap()
            .1
            .clone()
    };
    let (a, b, ff, g, p) = (id("a"), id("b"), id("f"), id("g"), id("p"));
    for (task, run) in [(&a, "run-a"), (&b, "run-b"), (&ff, "run-f"), (&g, "run-g")] {
        follow_run(&f, task, run);
    }
    // b: released by an End projection.
    f.h()
        .project_conversation_plan_link(storage::conversation_plan::PlanLinkProjection {
            kind: PlanLinkKind::Delegate,
            source_id: "run-b".into(),
            generation: None,
            stamp: 1,
            status: PlanTaskStatus::Completed,
            guard: ProjectionGuard::End,
            source_run_id: None,
        })
        .unwrap();
    // c: a current lane link; d: a lane detached with no sync; h: a lane with a receipt that
    // does not parse.
    let c = linked_lane(&f, 2);
    let _d = linked_lane(&f, 3);
    manage_lane(&f, 3, 1, LaneManagementAction::Detach);
    let _h = linked_lane(&f, 4);
    receipt(&f, "lane-4", "bad-json", SqlValue::Text("{".into()));
    // f and g: stored values that do not decode.
    f.sql()
        .execute_batch(
            "UPDATE conversation_plan_links SET generation = 'bad' WHERE source_id = 'run-f';
             UPDATE conversation_plan_links SET source_id = x'80' WHERE source_id = 'run-g';",
        )
        .unwrap();
    // An active row on the parent, and another owner's active row on b's (released) leaf.
    let plan = storage::conversation_plan::plan_id_for_thread(OWNER);
    f.sql()
        .execute(
            "INSERT INTO conversation_plan_links(source_kind, source_id, plan_id, task_id, \
             owner_thread_id, parent_run_id, generation, source_stamp, state, created_ns) VALUES \
             ('delegate','run-p',?1,?2,?3,NULL,0,0,'active',1), \
             ('delegate','run-other',?1,?4,'other',NULL,0,0,'active',1)",
            rusqlite::params![plan, p, OWNER, b],
        )
        .unwrap();

    let (links, skipped) = read(&f, OWNER);
    assert_eq!(
        links,
        vec![(a, run_link("run-a")), (c, lane_link("lane-2"))]
    );
    assert_eq!(skipped, 3, "the links of f, g and h are unreadable");
}

/// A fresh fixture whose lane-1 is followed from relation 1; returns the leaf.
fn followed() -> (Fixture, String) {
    let f = Fixture::new();
    lead_thread(&f);
    let task = linked_lane(&f, 1);
    (f, task)
}

fn same_project(f: &Fixture) {
    f.sql()
        .execute_batch(
            "UPDATE threads SET project_id='same-project' WHERE thread_id IN ('thread-1','lead');",
        )
        .unwrap();
    let lead_root = snapshot().record;
    f.h().upsert_run_context(&lead_root).unwrap();
}

fn seed_lead_b(f: &Fixture) {
    f.sql()
        .execute_batch(
            "INSERT INTO threads(thread_id,project_id,root_run_id,chat_role,archived,created_at_ns,updated_at_ns,source)
             VALUES ('lead-b','same-project','lead-b-root','Orchestrator',0,1,1,'runtime');",
        )
        .unwrap();
    let mut root = snapshot().record;
    root.run_id = "lead-b-root".into();
    root.name = "chat:Orchestrator:lead-b".into();
    f.h().upsert_run_context(&root).unwrap();
}

fn move_lane(f: &Fixture, revision: u64, to: &str, from: &str) {
    f.h()
        .apply_lane_move_transition(
            LaneManagementRequest {
                operation_id: format!("read-move-{revision}"),
                lane_id: "lane-1".into(),
                expected_management_revision: revision,
                action: LaneManagementAction::Move {
                    lead_thread_id: to.into(),
                    expected_lead_root_run_id: format!("{to}-root"),
                    confirmed_live_lead: None,
                },
            },
            LaneManagementActor::User,
            None,
            LaneMoveFence {
                old_lead_thread_id: from.into(),
                old_lead_root_run_id: Some(format!("{from}-root")),
                lead_live: false,
            },
            40,
        )
        .unwrap();
}

fn node_rows(f: &Fixture) -> String {
    f.sql()
        .query_row(
            "SELECT json_group_array(json_array(ord, task_id, parent_id, position, depth, title, \
             description, result, blocker, weight, status, share_json, child_count)) \
             FROM conversation_plan_nodes",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_lane_link_leaves_the_read_with_the_relation_and_a_sync_agrees() {
    type Prepare = fn(&Fixture);
    let still_followed: [(&str, Prepare); 2] = [
        ("current", |_| {}),
        ("set_policy", |f| {
            manage_lane(
                f,
                1,
                1,
                LaneManagementAction::SetPolicy {
                    policy: ManagedLanePolicy::Summary,
                },
            );
        }),
    ];
    for (name, prepare) in still_followed {
        let (f, task) = followed();
        prepare(&f);
        assert_eq!(
            read(&f, OWNER).0,
            vec![(task.clone(), lane_link("lane-1"))],
            "{name}"
        );
        let (status, _) = sync(&f, &task);
        assert_ne!(status, Some(PlanTaskStatus::Interrupted), "{name}");
        assert!(link_active(&f), "{name}");
    }

    let ended: [(&str, Prepare); 5] = [
        ("detach", |f| {
            manage_lane(f, 1, 1, LaneManagementAction::Detach);
        }),
        ("reattach to the same lead", |f| {
            same_project(f);
            manage_lane(f, 1, 1, LaneManagementAction::Detach);
            manage_lane(
                f,
                1,
                2,
                LaneManagementAction::Reattach {
                    lead_thread_id: "lead".into(),
                    expected_lead_root_run_id: "lead-root".into(),
                },
            );
        }),
        ("move to another lead", |f| {
            same_project(f);
            seed_lead_b(f);
            move_lane(f, 1, "lead-b", "lead");
        }),
        ("move away and back", |f| {
            same_project(f);
            seed_lead_b(f);
            move_lane(f, 1, "lead-b", "lead");
            move_lane(f, 2, "lead", "lead-b");
        }),
        ("lane thread deleted", |f| {
            f.sql()
                .execute(
                    "INSERT INTO thread_tombstones(thread_id, family_key, deleted_at_ns) \
                     VALUES ('thread-1', 'family', 1)",
                    [],
                )
                .unwrap();
        }),
    ];
    for (name, prepare) in ended {
        let (f, task) = followed();
        prepare(&f);
        assert_eq!(
            read(&f, OWNER),
            (vec![], 0),
            "{name}: left out before any sync"
        );
        let before = node_rows(&f);
        f.h().sync_lane_plan_link(&source()).unwrap();
        assert!(!link_active(&f), "{name}");
        if name == "lane thread deleted" {
            assert_eq!(node_rows(&f), before, "{name}: the leaf is not touched");
        } else {
            assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Interrupted), "{name}");
        }
        assert_eq!(
            read(&f, OWNER),
            (vec![], 0),
            "{name}: stays out after the sync"
        );
    }
}

#[test]
fn a_deleted_owner_fails_the_read_and_a_sync_only_releases() {
    let (f, task) = followed();
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id, family_key, deleted_at_ns) \
             VALUES ('lead', 'family', 1)",
            [],
        )
        .unwrap();
    let before = node_rows(&f);
    assert!(matches!(
        f.h().conversation_plan_tree_with_links(OWNER, None, None),
        Err(StorageError::Tombstoned { .. })
    ));
    assert!(matches!(
        f.h().conversation_plan_summary_with_links(OWNER),
        Err(StorageError::Tombstoned { .. })
    ));
    let applied = f.h().sync_lane_plan_link(&source()).unwrap();
    assert_eq!(applied.link, Some(PlanLinkOutcome::Released));
    assert!(!link_active(&f));
    assert_eq!(node_rows(&f), before);
    let _ = task;
}

#[test]
fn a_database_error_is_not_an_empty_read_and_releases_nothing() {
    let (f, task) = followed();
    let settled = revision(&f);
    f.sql()
        .execute_batch("ALTER TABLE lane_management_receipts RENAME TO receipts_away;")
        .unwrap();
    let error = f
        .h()
        .conversation_plan_tree_with_links(OWNER, None, None)
        .unwrap_err();
    assert!(!error.is_data_decode_error(), "{error:?}");
    assert!(f.h().conversation_plan_summary_with_links(OWNER).is_err());
    assert!(f.h().sync_lane_plan_link(&source()).is_err());
    assert!(link_active(&f));
    assert_eq!(revision(&f), settled);
    f.sql()
        .execute_batch("ALTER TABLE receipts_away RENAME TO lane_management_receipts;")
        .unwrap();
    assert_eq!(read(&f, OWNER).0, vec![(task, lane_link("lane-1"))]);
}

#[test]
fn a_failed_owner_check_does_not_release_a_projected_link() {
    let f = Fixture::new();
    lead_thread(&f);
    let task = add_leaf(&f, "delegated");
    follow_run(&f, &task, "run-1");
    let end = |status| storage::conversation_plan::PlanLinkProjection {
        kind: PlanLinkKind::Delegate,
        source_id: "run-1".into(),
        generation: None,
        stamp: 1,
        status,
        guard: ProjectionGuard::End,
        source_run_id: None,
    };
    f.sql()
        .execute_batch("ALTER TABLE thread_tombstones RENAME TO tombstones_away;")
        .unwrap();
    let error = f
        .h()
        .project_conversation_plan_link(end(PlanTaskStatus::Completed))
        .unwrap_err();
    assert!(
        !matches!(error, StorageError::Tombstoned { .. }),
        "{error:?}"
    );
    f.sql()
        .execute_batch("ALTER TABLE tombstones_away RENAME TO thread_tombstones;")
        .unwrap();
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Pending));
    assert_eq!(read(&f, OWNER).0, vec![(task.clone(), run_link("run-1"))]);
    f.h()
        .project_conversation_plan_link(end(PlanTaskStatus::Completed))
        .unwrap();
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Completed));
    assert_eq!(read(&f, OWNER), (vec![], 0));
}

#[test]
fn a_receipt_that_is_not_a_known_management_action_is_unreadable_and_never_released() {
    let kinds: [(&str, SqlValue); 5] = [
        ("invalid json", SqlValue::Text("{".into())),
        (
            "numeric type",
            SqlValue::Text(r#"{"action":{"type":1}}"#.into()),
        ),
        ("blob", SqlValue::Blob(vec![0x80])),
        (
            "unknown type",
            SqlValue::Text(r#"{"action":{"type":"unknown"}}"#.into()),
        ),
        (
            "empty type",
            SqlValue::Text(r#"{"action":{"type":""}}"#.into()),
        ),
    ];
    for (name, request) in kinds {
        let (f, lane_task) = followed();
        let healthy = add_leaf(&f, "delegated");
        follow_run(&f, &healthy, "run-healthy");
        receipt(&f, "lane-1", "damaged", request);
        let settled = (revision(&f), leaf(&f, &lane_task));
        let (links, skipped) = read(&f, OWNER);
        assert_eq!(links, vec![(healthy, run_link("run-healthy"))], "{name}");
        assert_eq!(skipped, 1, "{name}");
        let error = f.h().sync_lane_plan_link(&source()).unwrap_err();
        assert!(error.is_data_decode_error(), "{name}: {error:?}");
        assert!(link_active(&f), "{name}");
        assert_eq!((revision(&f), leaf(&f, &lane_task)), settled, "{name}");
    }

    // A lane the owner no longer manages ends without its receipts being read.
    let (f, task) = followed();
    manage_lane(&f, 1, 1, LaneManagementAction::Detach);
    receipt(
        &f,
        "lane-1",
        "damaged",
        SqlValue::Text(r#"{"action":{"type":"unknown"}}"#.into()),
    );
    assert_eq!(read(&f, OWNER), (vec![], 0));
    f.h().sync_lane_plan_link(&source()).unwrap();
    assert_eq!(leaf(&f, &task), Some(PlanTaskStatus::Interrupted));
    assert!(!link_active(&f));
}
