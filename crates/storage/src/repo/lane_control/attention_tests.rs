//! The statements of the attention read path, on the bundled engine.
use super::*;
use crate::Database;

/// The plan of `sql`, one line per step, with every parameter bound to text.
fn plan(db: &Database, sql: &str) -> Vec<String> {
    let mut statement = db
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap();
    let params = vec!["x"; statement.parameter_count()];
    statement
        .query_map(rusqlite::params_from_iter(params), |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn statements() -> Vec<(&'static str, String)> {
    vec![
        ("PENDING_QUESTION_ROWS", PENDING_QUESTION_ROWS.to_owned()),
        (
            "PENDING_QUESTIONS count",
            format!("SELECT COUNT(*) {PENDING_QUESTIONS}"),
        ),
        ("DESTINATIONS_SQL", DESTINATIONS_SQL.to_owned()),
        (
            "REQUESTER_QUESTION_COUNT",
            crate::repo::user_questions::requester_question_count_sql(),
        ),
        ("LATEST_VERIFICATION", LATEST_VERIFICATION.to_owned()),
        ("REQUEST_REVISION", REQUEST_REVISION.to_owned()),
        ("REVIEWER_PHASE", REVIEWER_PHASE.to_owned()),
        ("ELIGIBLE_PAGE", ELIGIBLE_PAGE.to_owned()),
        ("LANE_ELIGIBLE", LANE_ELIGIBLE.to_owned()),
        ("STALL_ROWS", STALL_ROWS.to_owned()),
    ]
}

// Given: the schema after every migration
// When: each statement of the attention read path is planned
// Then: none scans a table per lane, and the lane, lead and question lookups name their indexes
#[test]
fn attention_statements_search_by_index_and_never_scan_a_table() {
    let db = Database::open_in_memory().unwrap();
    let plans = statements()
        .into_iter()
        .map(|(name, sql)| (name, plan(&db, &sql)))
        .collect::<Vec<_>>();
    for (name, plan) in &plans {
        assert!(
            plan.iter().all(|step| !step.starts_with("SCAN")),
            "{name}: {plan:?}"
        );
    }
    let expected: [(&str, &[&str]); 8] = [
        (
            "PENDING_QUESTION_ROWS",
            &[
                "SEARCH r USING INDEX lane_question_routes_lane (lane_id=? AND management_revision=?)",
                "SEARCH q USING INDEX sqlite_autoindex_user_questions_1 (id=?)",
            ],
        ),
        (
            "PENDING_QUESTIONS count",
            &[
                "SEARCH r USING INDEX lane_question_routes_lane (lane_id=? AND management_revision=?)",
                "SEARCH q USING INDEX sqlite_autoindex_user_questions_1 (id=?)",
            ],
        ),
        (
            "DESTINATIONS_SQL",
            &[
                "SEARCH d USING INDEX sqlite_autoindex_lane_delivery_destinations_1 (thread_id=?)",
                "SEARCH lane_notifications USING COVERING INDEX lane_notifications_lane_pending (lane_id=? AND management_revision=?)",
                "SEARCH lane_recovery_episodes USING INDEX lane_recovery_active_destination (destination_thread_id=?)",
                "SEARCH n USING COVERING INDEX lane_notifications_lane_pending (lane_id=? AND management_revision=? AND destination_thread_id=?)",
            ],
        ),
        (
            "REQUESTER_QUESTION_COUNT",
            &[
                "SEARCH q USING INDEX sqlite_autoindex_user_questions_1 (id=?)",
                "SEARCH user_questions USING INDEX user_questions_run (run_id=?)",
                "SEARCH user_question_links USING INDEX user_question_links_run (run_id=?)",
            ],
        ),
        (
            "LATEST_VERIFICATION",
            &["SEARCH lane_verifications USING INDEX lane_verifications_lane (lane_id=?)"],
        ),
        (
            "ELIGIBLE_PAGE",
            &[
                "SEARCH l USING INDEX idx_lanes_lead_id (lead_thread_id=? AND lane_id>?)",
                "SEARCH t USING COVERING INDEX sqlite_autoindex_threads_1 (thread_id=?)",
            ],
        ),
        (
            "LANE_ELIGIBLE",
            &[
                "SEARCH l USING INDEX sqlite_autoindex_lanes_1 (lane_id=?)",
                "SEARCH t USING COVERING INDEX sqlite_autoindex_threads_1 (thread_id=?)",
            ],
        ),
        (
            "STALL_ROWS",
            &[
                "SEARCH lane_stall_episodes USING INDEX sqlite_autoindex_lane_stall_episodes_2 (lane_id=? AND management_revision=? AND progress_epoch=?)",
                "SEARCH lanes USING INDEX sqlite_autoindex_lanes_1 (lane_id=?)",
            ],
        ),
    ];
    for (name, steps) in expected {
        let plan = &plans.iter().find(|(n, _)| *n == name).unwrap().1;
        for step in steps {
            assert!(
                plan.iter().any(|line| line == step),
                "{name}: {step}\n{plan:?}"
            );
        }
    }
    for name in ["PENDING_QUESTION_ROWS", "ELIGIBLE_PAGE"] {
        let plan = &plans.iter().find(|(n, _)| *n == name).unwrap().1;
        assert!(
            plan.iter().all(|line| !line.contains("TEMP B-TREE")),
            "{name}: {plan:?}"
        );
    }
    let destinations = &plans
        .iter()
        .find(|(n, _)| *n == "DESTINATIONS_SQL")
        .unwrap()
        .1;
    assert!(
        destinations
            .iter()
            .all(|line| !line.contains("lane_notifications_pending")),
        "{destinations:?}"
    );
}

// Given: the source of the attention derivation
// When: it is read for the two calls that used to scan every lane per lane
// Then: neither appears: readiness is derived from the records already read
#[test]
fn the_attention_derivation_never_calls_target_or_the_live_report_scan() {
    let source = include_str!("attention.rs");
    for forbidden in ["target(", "lanes::reports"] {
        assert!(!source.contains(forbidden), "{forbidden}");
    }
}
