//! ADR 0050 end to end below the wire: the states a cluster's writer produces are applied by the
//! lead's writer, and the lead's listing shows each lane's latest report as typed references,
//! as text an earlier build stored, or as unreadable, never as "no report".
#[path = "support/federation_cluster.rs"]
mod federation_cluster;
#[path = "support/federation_local.rs"]
mod federation_local;

use federation_cluster::{Cluster, PEER};
use federation_local::{INSTANCE, LEAD, Local, row};
use serde_json::{Value, json};
use storage::federation_link::StateView;
use storage::lanes::{
    LANE_LIST_PAGE_MAX, LaneArtifactRef, LaneListRequest, LaneReportArtifactRef, LaneStatus,
};

const MISMATCH: &str = "7";

fn insert_report(c: &Cluster, lane: &str, artifact_refs: &str) {
    c.sql()
        .execute_batch(&format!(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'ready','s',\
                 '{artifact_refs}',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{lane}';
             UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{lane}';"
        ))
        .unwrap();
}

// Given: six cluster lanes: a report an earlier build stored, a typed one, a typed one whose
//        number reaches the lead as a string, one whose latest report the cluster cannot read,
//        one with no references, and one whose report reaches the lead as a string
// When: the lead's writer applies the states the cluster's writer produced and lists the lanes
// Then: each lane shows what it can be read as, an unreadable one says so and keeps no report,
//       and none of them hides another
#[test]
fn a_cluster_lanes_report_reaches_the_lead_typed_as_text_or_as_unreadable() {
    let c = Cluster::new();
    let remote: Vec<String> = (1..=6)
        .map(|n| c.open(PEER, &format!("fed-lane-{n}"), &format!("open-{n}")))
        .collect();
    // L1: strings, as an earlier build stored them.
    insert_report(&c, &remote[0], r#"["x"]"#);
    // L2 and L3: typed.
    let typed = || {
        vec![LaneArtifactRef::PullRequest {
            repo: "turtton/evorch".into(),
            number: 1930,
        }]
    };
    c.report_with(&remote[1], LaneStatus::Ready, 'b', "typed", typed());
    c.report_with(&remote[2], LaneStatus::Ready, 'c', "typed", typed());
    // L4: a latest report row that no longer decodes at the cluster.
    c.report(&remote[3], LaneStatus::Ready, 'd', "broken");
    insert_report(&c, &remote[3], "not json");
    // L5 and L6: healthy, and reported with no references.
    c.report(&remote[4], LaneStatus::Ready, 'e', "none");
    c.report(&remote[5], LaneStatus::Ready, 'f', "none");

    let states = c
        .h()
        .federation_lane_states(PEER.into(), c.instance.clone(), remote.clone(), 1 << 20)
        .unwrap();
    assert!(states.unknown.is_empty() && states.deferred.is_empty());

    let local = Local::new();
    let lanes: Vec<_> = (1..=6).map(|n| local.open(&format!("k{n}"))).collect();
    let rows = lanes
        .iter()
        .zip(&remote)
        .enumerate()
        .map(|(i, (lane, remote))| {
            let seq = u64::try_from(i + 1).unwrap();
            row(
                seq,
                &format!("n{seq}"),
                remote,
                &lane.lane_id,
                "ready",
                false,
                json!({}),
            )
        })
        .collect();
    local.accept(0, None, 6, rows);

    let views = states
        .lanes
        .iter()
        .map(|record| {
            let mut state: Value = serde_json::from_str(&record.state_json).unwrap();
            // The wire is the one thing this test changes: two states arrive as another build
            // would have sent them.
            if record.remote_lane_id == remote[2] {
                state["latest_report"]["artifact_refs"][0]["number"] = json!(MISMATCH);
            }
            if record.remote_lane_id == remote[5] {
                state["latest_report"] = json!("a report that is not an object");
            }
            StateView {
                remote_lane_id: record.remote_lane_id.clone(),
                ended: false,
                state_json: state.to_string(),
            }
        })
        .collect();
    assert!(
        local
            .h()
            .federation_apply_states(local.binding.clone(), INSTANCE.into(), 6, views, vec![], 40)
            .unwrap()
    );

    let items = local
        .h()
        .lane_list(LaneListRequest {
            lead_thread_id: LEAD.into(),
            policy: None,
            cursor: None,
            limit: LANE_LIST_PAGE_MAX,
            include_closed: false,
        })
        .unwrap()
        .items;
    assert_eq!(items.len(), 6);
    let item = |n: usize| {
        items
            .iter()
            .find(|item| item.lane_id == lanes[n - 1].lane_id)
            .unwrap()
    };
    let refs = |n: usize| {
        item(n)
            .latest_report
            .as_ref()
            .map(|report| report.artifact_refs.clone())
    };
    assert_eq!(
        refs(1),
        Some(vec![LaneReportArtifactRef::Text("x".into())]),
        "an earlier build's string is text"
    );
    let typed_refs = Some(vec![LaneReportArtifactRef::Typed(
        LaneArtifactRef::PullRequest {
            repo: "turtton/evorch".into(),
            number: 1930,
        },
    )]);
    assert_eq!(refs(2), typed_refs);
    assert_eq!(refs(5), Some(vec![]), "no references is a readable report");
    for n in [1, 2, 5] {
        assert!(!item(n).latest_report_unreadable, "lane {n}");
    }
    for (n, why) in [
        (3, "a number of the wrong type"),
        (4, "the cluster marked its latest report unreadable"),
        (6, "a report that is not an object"),
    ] {
        assert!(item(n).latest_report_unreadable, "lane {n}: {why}");
        assert!(item(n).latest_report.is_none(), "lane {n}: {why}");
    }
}
