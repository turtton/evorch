//! The questions, lane and approval the Web's browser test serves for Decisions, and where it
//! taps them. gui's `shell_tests/web_shell/decisions_points.rs` draws the same values natively
//! and checks that every point lies in the widget it names, as the sandbox cannot build the
//! browser's client.

use serde_json::{Value, json};
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::artifacts::{ArtifactMetadata, ArtifactRef};
use workbench_protocol::namespaces::lanes::LaneReportRefView;
use workbench_protocol::{RefResolution, ReportRefView};

/// A time ahead of any run, so that an age reads "just now" and its line keeps one width.
pub const FUTURE: &str = "4102444800000";

/// "Decisions" in the top bar of a phone's conversation.
pub const DECISIONS_BUTTON: (f64, f64) = (300.0, 25.0);

// `with_a_question` on a phone: the row of the question, its answer field and "Send answer".
pub const QUESTION_ROW: (f64, f64) = (195.0, 166.0);
pub const ANSWER_FIELD: (f64, f64) = (200.0, 457.0);
pub const SEND_ANSWER: (f64, f64) = (84.0, 495.0);

/// Project `proj-1` with its thread `thr-1`.
pub fn thread_items() -> Vec<Value> {
    vec![
        json!({"type": "project", "payload": {"id": "proj-1", "display_name": "evorch",
            "thread_count": 1, "revision": "1"}}),
        json!({"type": "thread", "payload": {"id": "thr-1", "project": "proj-1",
            "title": "Fix the login redirect", "state": "idle", "revision": "1",
            "updated_at": "1700000000000"}}),
    ]
}

/// The root of `thr-1` and the question it asks the person.
pub fn question_items() -> Vec<Value> {
    let agent = json!({"actor": "agent", "surface": "none", "agent_run_id": "run-root"});
    vec![
        json!({"type": "run", "payload": {"id": "run-root", "thread": "thr-1",
            "role": "orchestrator", "phase": "waiting_for_user", "revision": "1"}}),
        json!({"type": "question", "payload": {
            "id": "q-1",
            "requester": {"run": "run-root", "thread": "thr-1", "root_run": "run-root"},
            "target": {"type": "user"},
            "management_revision": "1", "routing_revision": "1",
            "blocking": true,
            "group": {"id": "g-1", "title": "Which fallback?", "index": 0, "size": 1},
            "heading": "Fallback", "body": "Where should an invalid next go?",
            "options": ["home", "root"],
            "revision": "9000", "sequence": "1", "raised_by": agent,
        }}),
    ]
}

/// The detail of lane `lane-1`, `thr-1` led by `thr-lead`, whose latest report says `status`.
pub fn lane(status: &str, reported_at: &str) -> Value {
    json!({
        "summary": {
            "lane_id": "lane-1", "thread_id": "thr-1", "lead_thread_id": "thr-lead",
            "policy": "attached", "management_revision": "5", "brief_revision": "2",
            "objective_preview": "Cover the redirect with tests", "generation": "1",
            "start": "started", "last_activity_at": reported_at, "latest_report_status": status,
            "revision": "1", "root_run": "run-root",
        },
        "latest_report": {
            "seq": "3", "status": status,
            "summary": "Redirect tests written; running the suite. Waiting for your decision about the fallback before I implement the changes to the login flow. Currently the frontend and backend disagree on how to handle an invalid redirect. Once you confirm the target, I can update both implementations and add a regression test.",
            "needs_human": true, "management_revision": "5", "brief_revision": "2",
            "created_at": reported_at,
        },
        "delivery": {"held": false, "pending_count": 0},
        "attention": [],
    })
}

/// The page and the picture of the lane's own thread that [`lane_with_page`] names.
pub const PAGE_ID: &str = "artifact-02020202020202020202020202020202";
pub const IMAGE_ID: &str = "artifact-03030303030303030303030303030303";

/// [`lane`], with a report that names a page and a picture of the lane's own thread.
pub fn lane_with_page() -> Value {
    let attached = |id: &str, title: &str, media_type: &str| ReportRefView {
        claim: LaneReportRefView::Artifact { id: id.to_owned() },
        resolution: Some(RefResolution::Artifact {
            metadata: ArtifactMetadata {
                reference: ArtifactRef {
                    project: ProjectId::new("proj-1").unwrap(),
                    thread: ThreadId::new("thr-1").unwrap(),
                    artifact_id: id.to_owned(),
                    digest: "02".repeat(32),
                },
                title: title.to_owned(),
                media_type: media_type.to_owned(),
                byte_len: 11,
            },
        }),
    };
    let mut detail = lane("ready", FUTURE);
    detail["latest_report"]["artifact_refs"] = serde_json::to_value([
        attached(PAGE_ID, "page.html", "text/html"),
        attached(IMAGE_ID, "shot.png", "image/png"),
    ])
    .unwrap();
    detail
}

/// The lead `thr-lead` of `thr-1`, its own question and an approval of the lane's run.
pub fn lead_items() -> Vec<Value> {
    let agent = json!({"actor": "agent", "surface": "none", "agent_run_id": "run-lead"});
    vec![
        json!({"type": "run", "payload": {"id": "run-lead", "thread": "thr-lead",
            "role": "orchestrator", "phase": "waiting_for_user", "revision": "1"}}),
        json!({"type": "question", "payload": {
            "id": "q-lead",
            "requester": {"run": "run-lead", "thread": "thr-lead", "root_run": "run-lead"},
            "target": {"type": "user"},
            "management_revision": "1", "routing_revision": "1",
            "blocking": false,
            "group": {"id": "g-lead", "title": "Ship it this week?", "index": 0, "size": 1},
            "heading": "Ship", "body": "Ship the redirect fix this week?",
            "options": ["Yes", "No"],
            "revision": "9001", "sequence": "2", "raised_by": agent,
        }}),
        json!({"type": "approval", "payload": {"id": "approval-1", "core_epoch": "7",
            "revision": "1", "thread": "thr-1", "run": "run-root", "tool_name": "shell",
            "summary": "{\"command\":\"true\"}", "summary_truncated": false,
            "input_bytes": "18", "state": "pending"}}),
    ]
}

/// [`lead_snapshot`] with the lane's thread half way through its plan.
pub fn board_snapshot() -> Vec<Value> {
    let mut items = lead_snapshot();
    for item in &mut items {
        if item["type"] == "thread" && item["payload"]["id"] == "thr-1" {
            item["payload"]["plan_progress"] = json!({"completed": 1, "total": 2});
        }
    }
    items
}

/// A plan of `leaves` tasks of which `completed` are done.
fn progress(leaves: u32, completed: u32) -> Value {
    let counts = |pending: u32, completed: u32| {
        json!({"pending": pending, "in_progress": 0, "completed": completed, "blocked": 0,
            "interrupted": 0})
    };
    json!({"node_count": leaves, "leaf_count": leaves,
        "leaf_counts": counts(leaves - completed, completed), "weighted_ppm": counts(0, 0)})
}

/// One task of the lane's plan.
fn task(position: u32, title: &str, status: &str) -> Value {
    json!({"task_id": format!("task-{position}"), "parent_id": null, "position": position,
        "depth": 0, "title": title, "weight": 1, "status": status, "child_count": 0,
        "progress_ppm": {"pending": 0, "in_progress": 0, "completed": 0, "blocked": 0,
            "interrupted": 0}})
}

/// What the core answers to the reads Decisions and the Lanes board make: the namespace, the
/// kind and the payload of the reply to the query `name`.
pub fn reply(name: &str, query: &Value) -> Option<(&'static str, &'static str, Value)> {
    match name {
        // Only the lead manages the lane, and none was detached.
        "list_lanes" => {
            let managed = query["lead_thread"] == "thr-lead" && query["detached"] != true;
            let items = if managed {
                json!([lane("ready", FUTURE)["summary"]])
            } else {
                json!([])
            };
            let page = json!({"items": items, "snapshot_revision": "1"});
            Some(("lanes", "lanes", page))
        }
        // No lane notice has a problem, so the board draws no section for them once read.
        "list_lane_record_issues" => Some((
            "lanes",
            "lane_record_issues",
            json!({"items": [], "snapshot_revision": "1"}),
        )),
        "get_lane" if query["lane_id"] == "lane-1" => {
            Some(("lanes", "lane", lane("ready", FUTURE)))
        }
        "list_run_details" => {
            let items = if query["thread"] == "thr-lead" {
                json!([{"summary": {"id": "run-lead", "thread": "thr-lead", "role": "orchestrator",
                    "phase": "waiting_for_user", "revision": "1"},
                    "name": "run-lead", "lifecycle": "active", "source": "live",
                    "child_count": 0, "revision": "1"}])
            } else {
                json!([])
            };
            let page = json!({"items": items, "snapshot_revision": "1"});
            Some(("execution", "run_details", page))
        }
        "get_conversation_plan" if query["thread"] == "thr-lead" => Some((
            "execution",
            "conversation_plan",
            json!({"thread": "thr-lead", "plan_id": "plan-lead", "revision": "1",
                "progress": progress(3, 1), "updated_at_unix_ms": null, "lane_leaves": 1}),
        )),
        "read_conversation_plan_tree" if query["thread"] == "thr-1" => Some((
            "execution",
            "conversation_plan_tree",
            json!({"plan_id": "plan-lane", "revision": "1", "progress": progress(2, 1),
                "nodes": [task(0, "Write the redirect tests", "completed"),
                    task(1, "Run the suite", "pending")],
                "next_cursor": null}),
        )),
        "list_lead_attention" => {
            let groups = if query["lead_thread"] == "thr-lead" {
                json!([{"lane": "lane-1", "management_revision": "5", "items": [{
                    "id": "attention-1", "lane": "lane-1", "lead_thread": "thr-lead",
                    "management_revision": "5", "revision": "1",
                    "kind": {"type": "ready_unclosed",
                        "payload": {"ready_seq": "3", "readiness": "no_evidence"}},
                    "since": FUTURE, "summary": "Ready to close", "evidence_refs": [],
                    "available_actions": ["close"],
                }]}])
            } else {
                json!([])
            };
            Some(("lanes", "lead_attention", json!({"groups": groups})))
        }
        "get_question_group_context" => {
            let refs = if query["group_id"] == "g-lead" {
                json!([{"claim": {"kind": "lane_report", "lane_id": "lane-1", "seq": "3"},
                    "origin": "lead",
                    "resolution": {"state": "lane_report", "lane_thread": "thr-1",
                        "status": "ready", "summary": "Redirect tests written",
                        "created_at": FUTURE}}])
            } else {
                json!([])
            };
            Some((
                "questions",
                "group_context",
                json!({"group": query["group_id"],
                "reports": [], "refs": refs}),
            ))
        }
        _ => None,
    }
}

/// Where the browser test of a lead's Decisions taps at one size.
pub struct LeadPoints {
    pub size: (u32, u32),
    /// The button that folds the panes under the dock's right column, where the page has one.
    pub collapse_below: Option<(f64, f64)>,
    /// The lane's item; it is named by the lane's id while the page has listed no lanes.
    pub lane_item: (f64, f64),
    /// Only the native test reads the names of widgets.
    #[allow(dead_code)]
    pub lane_label: &'static str,
    pub lead_row: (f64, f64),
    pub option: (f64, f64),
    pub send: (f64, f64),
}

pub const LEAD_PHONE: LeadPoints = LeadPoints {
    size: (390, 844),
    collapse_below: None,
    lane_item: (195.0, 556.0),
    lane_label: "lane-1",
    lead_row: (192.0, 166.0),
    option: (53.0, 450.0),
    send: (84.0, 556.0),
};

pub const LEAD_WIDE: LeadPoints = LeadPoints {
    size: (1280, 800),
    collapse_below: Some((976.0, 398.0)),
    lane_item: (1120.0, 484.0),
    lane_label: "Fix the login redirect",
    lead_row: (1117.0, 171.0),
    option: (1013.0, 447.0),
    send: (1044.0, 572.0),
};

/// The first cut of the lead `thr-lead`, its lane `thr-1` and what waits for the person: each
/// one's own question and an approval of the lane's run.
pub fn lead_snapshot() -> Vec<Value> {
    let mut items = thread_items();
    for item in &mut items {
        if item["type"] == "thread" {
            item["payload"]["lane"] = json!(true);
            item["payload"]["lead_thread"] = json!("thr-lead");
        }
    }
    items.push(
        json!({"type": "thread", "payload": {"id": "thr-lead", "project": "proj-1",
        "title": "Lead", "state": "idle", "revision": "1", "updated_at": "1700000000000"}}),
    );
    items.extend(question_items());
    items.extend(lead_items());
    items
}

/// Where the browser test of a lead's Lanes board taps at one size.
pub struct BoardPoints {
    pub size: (u32, u32),
    /// The lane row's title, which expands it.
    pub row_title: (f64, f64),
    /// The row's "Needs you", on the page that leaves the board for Decisions.
    pub needs_you: Option<(f64, f64)>,
}

pub const BOARD_PHONE: BoardPoints = BoardPoints {
    size: (390, 844),
    row_title: (180.0, 242.0),
    needs_you: Some((161.0, 270.0)),
};

pub const BOARD_WIDE: BoardPoints = BoardPoints {
    size: (900, 800),
    row_title: (397.0, 197.0),
    needs_you: None,
};
