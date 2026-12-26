//! Crate-internal checks of the plan read with links: one snapshot for the page and its links,
//! the lane relation's receipts, and the query plans of the statements the read adds.
use std::collections::HashSet;

use rusqlite::{Connection, Transaction};

use super::*;
use crate::conversation_plan::{CurrentPlanLink, LaneLinkRequest};
use crate::lane_management::{LaneManagementAction, LaneManagementRequest, ManagedLanePolicy};
use crate::lanes::{LaneBrief, NewLane};
use crate::repo::lanes;
use crate::{Database, Storage, StorageConfig};

fn plans(conn: &Connection, sql: &str, params: usize) -> Vec<String> {
    let bound = vec!["x"; params];
    conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(rusqlite::params_from_iter(bound), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn the_statements_of_the_link_read_use_their_indexes() {
    let db = Database::open_in_memory().unwrap();
    let relation = links::lane_relation_sql();
    for (sql, params, expected) in [
        (
            links::CURRENT_LINKS_SQL,
            2,
            vec![
                "idx_conversation_plan_links_leaf",
                "SEARCH n USING PRIMARY KEY",
            ],
        ),
        (
            relation.as_str(),
            1,
            vec!["SEARCH lanes USING INDEX sqlite_autoindex_lanes_1"],
        ),
        (
            crate::repo::lanes::RELATION_EPOCH_SQL,
            1,
            vec!["SEARCH lane_management_receipts USING INDEX lane_management_receipts_lane"],
        ),
    ] {
        let plan = plans(&db.conn, sql, params);
        for needle in expected {
            assert!(
                plan.iter().any(|line| line.contains(needle)),
                "{needle}: {plan:?}"
            );
        }
        assert!(
            plan.iter()
                .all(|line| !line.starts_with("SCAN") || line.contains("subquery")),
            "no table scan: {plan:?}"
        );
    }
}

fn receipt(conn: &Connection, id: &str, request: &str) {
    conn.execute(
        "INSERT INTO lane_management_receipts(operation_id, lane_id, request_json, actor_json, \
         result_json, created_at_ns) VALUES (?1, 'l', ?2, '{}', '{}', 1)",
        rusqlite::params![id, request],
    )
    .unwrap();
}

/// Whether a receipt of the action starts a new management relation. The match is exhaustive
/// so that a new action cannot be added without deciding it here, and in `relation_epoch`.
const fn starts_a_relation(action: &LaneManagementAction) -> bool {
    match action {
        LaneManagementAction::SetPolicy { .. } => false,
        LaneManagementAction::Detach
        | LaneManagementAction::Reattach { .. }
        | LaneManagementAction::Move { .. } => true,
    }
}

#[test]
fn the_epoch_counts_the_receipts_of_every_management_action() {
    let db = Database::open_in_memory().unwrap();
    db.conn.pragma_update(None, "foreign_keys", false).unwrap();
    assert_eq!(lanes::relation_epoch(&db.conn, "l").unwrap(), 1);
    let actions = [
        LaneManagementAction::SetPolicy {
            policy: ManagedLanePolicy::Summary,
        },
        LaneManagementAction::Detach,
        LaneManagementAction::Reattach {
            lead_thread_id: "lead".into(),
            expected_lead_root_run_id: "root".into(),
        },
        LaneManagementAction::Move {
            lead_thread_id: "lead".into(),
            expected_lead_root_run_id: "root".into(),
            confirmed_live_lead: None,
        },
    ];
    let mut expected = 1;
    for (n, action) in actions.iter().enumerate() {
        let request = LaneManagementRequest {
            operation_id: format!("op-{n}"),
            lane_id: "l".into(),
            expected_management_revision: 1,
            action: action.clone(),
        };
        receipt(
            &db.conn,
            &format!("op-{n}"),
            &serde_json::to_string(&request).unwrap(),
        );
        expected += u64::from(starts_a_relation(action));
        assert_eq!(lanes::relation_epoch(&db.conn, "l").unwrap(), expected);
    }
    assert_eq!(expected, 4);
}

#[test]
fn a_receipt_that_cannot_be_classified_is_a_decode_error_not_a_miscount() {
    for (name, request) in [
        ("invalid json", "{"),
        ("numeric type", r#"{"action":{"type":1}}"#),
        ("missing type", r#"{"action":{}}"#),
        ("unknown type", r#"{"action":{"type":"unknown"}}"#),
        ("empty type", r#"{"action":{"type":""}}"#),
    ] {
        let db = Database::open_in_memory().unwrap();
        db.conn.pragma_update(None, "foreign_keys", false).unwrap();
        receipt(&db.conn, "damaged", request);
        let error = lanes::relation_epoch(&db.conn, "l").unwrap_err();
        assert!(error.is_data_decode_error(), "{name}: {error:?}");
    }
    let db = Database::open_in_memory().unwrap();
    db.conn.pragma_update(None, "foreign_keys", false).unwrap();
    db.conn
        .execute(
            "INSERT INTO lane_management_receipts(operation_id, lane_id, request_json, \
             actor_json, result_json, created_at_ns) VALUES ('blob', 'l', x'80', '{}', '{}', 1)",
            [],
        )
        .unwrap();
    assert!(
        lanes::relation_epoch(&db.conn, "l")
            .unwrap_err()
            .is_data_decode_error()
    );
}

fn new_lane(n: u32) -> NewLane {
    NewLane {
        lane_id: format!("lane-{n}"),
        thread_id: format!("thread-{n}"),
        origin_thread_id: "lead".into(),
        origin_run_id: "lead-root".into(),
        creation_key: format!("open-{n}"),
        brief: LaneBrief {
            verification_requirements: Default::default(),
            objective: "implement".into(),
            inputs: vec![],
            deliverables: vec![],
            acceptance_criteria: vec!["verified".into()],
            constraints: vec![],
            workspace: Default::default(),
            report_policy: event_bus::lane::LanePolicy::Attached,
        },
        start_seed: "seed".into(),
        project_id: None,
        project_root: None,
        title: None,
        at_ns: 1,
    }
}

fn request() -> LaneLinkRequest {
    LaneLinkRequest {
        task_id: None,
        title: "the lane".into(),
        fallback_title: "lane".into(),
        parent_run_id: None,
    }
}

fn leaf_ids(page: &PlanTreePage) -> HashSet<String> {
    page.nodes.iter().map(|node| node.task_id.clone()).collect()
}

fn links_in(tx: &Transaction<'_>, plan_id: &str) -> Vec<PlanNodeLinkRead> {
    links::current_links_in(tx, "lead", plan_id).unwrap().value
}

#[test]
fn a_page_and_its_links_come_from_one_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let config = StorageConfig {
        db_path: dir.path().join("snapshot.db"),
        ..Default::default()
    };
    let storage = Storage::open(config.clone()).unwrap();
    let handle = storage.handle();
    handle
        .upsert_threads_host(&[crate::threads::ThreadUpsert {
            thread_id: "lead".into(),
            root_run_id: Some("lead-root".into()),
            chat_role: Some("Orchestrator".into()),
            ..Default::default()
        }])
        .unwrap();
    handle
        .create_lane_with_plan_link(new_lane(1), request())
        .unwrap();

    let reader = Connection::open(&config.db_path).unwrap();
    let tx = read_tx(&reader).unwrap();
    let summary = summary_in(&tx, "lead").unwrap();
    let page = tree_page_in(&tx, "lead", None, None).unwrap();
    // Another connection commits a second lane and its leaf after the reader's snapshot began.
    handle
        .create_lane_with_plan_link(new_lane(2), request())
        .unwrap();
    let plan_id = summary.plan_id.clone().unwrap();
    let seen = links_in(&tx, &plan_id);
    let leaves = leaf_ids(&page);
    assert!(seen.iter().all(|link| leaves.contains(&link.task_id)));
    let lanes = seen
        .iter()
        .filter(|link| matches!(link.link, CurrentPlanLink::Lane { .. }))
        .count();
    assert_eq!(lanes, 1);
    assert!(u32::try_from(lanes).unwrap() <= summary.progress.leaf_count);
    drop(tx);

    let fresh = read_tx(&reader).unwrap();
    assert_eq!(links_in(&fresh, &plan_id).len(), 2);
}
