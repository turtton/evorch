//! One lane whose latest report no longer decodes must not hide the lead's other lanes from
//! attention or `inspect run` (#1880); that lane alone is left out of the report-derived items and
//! shown as unreadable.
use super::*;
use serde_json::Value;
use storage::lane_control::LaneAttentionKind;

/// A well-formed value of the wrong type: it does not decode as any reference.
const MISMATCH: &str = r#"[{"kind":"pull_request","repo":"o/n","number":"7"}]"#;

/// A later report row that does not decode becomes the lane's latest (reports are immutable).
fn break_latest_report(f: &Fixture, lane_id: &str, damage: &str) {
    f.sql()
        .execute_batch(&format!(
            "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
                 summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
             SELECT lane_id,latest_report_seq+1,management_revision,brief_revision,'working','s',\
                 '{damage}',0,'[]','lane_agent',4 FROM lanes WHERE lane_id='{lane_id}';
             UPDATE lanes SET latest_report_seq=latest_report_seq+1 WHERE lane_id='{lane_id}';"
        ))
        .unwrap();
}

fn kinds_of(f: &Fixture, lane_id: &str) -> Vec<&'static str> {
    f.h()
        .lane_attention(filter(), None, 20)
        .unwrap()
        .items
        .into_iter()
        .filter(|item| item.lane_id == lane_id)
        .map(|item| match item.kind {
            LaneAttentionKind::QuestionPending { .. } => "question",
            LaneAttentionKind::Blocked { .. } => "blocked",
            LaneAttentionKind::ReadyUnclosed { .. } => "ready_unclosed",
            _ => "other",
        })
        .collect()
}

#[test]
fn attention_and_inspect_keep_the_other_lanes_when_one_latest_report_is_undecodable() {
    for damage in ["not json", MISMATCH] {
        keeps_the_other_lanes(damage);
    }
}

fn keeps_the_other_lanes(damage: &str) {
    let f = Fixture::new();
    started(&f);
    f.lane(2, LanePolicy::Attached);
    f.h().upsert_run_context(&snapshot().record).unwrap();
    f.h().forward_lane_question(child_question(&f)).unwrap();
    f.h()
        .append_lane_report("lane-1", 1, report(LaneStatus::Blocked), 4)
        .unwrap();
    f.h()
        .append_lane_report("lane-2", 1, report(LaneStatus::Ready), 5)
        .unwrap();
    assert_eq!(kinds_of(&f, "lane-1"), ["blocked", "question"]);

    break_latest_report(&f, "lane-1", damage);

    // Attention: lane-2's report item stays, lane-1 keeps what does not come from its report.
    assert_eq!(kinds_of(&f, "lane-2"), ["ready_unclosed"]);
    assert_eq!(kinds_of(&f, "lane-1"), ["question"]);

    // Inspect: both lanes are shown, the broken one explicitly as unreadable.
    let section = Database::open_read_only(&f.config.db_path)
        .unwrap()
        .inspect_lane_diagnostics("lead-root", &["lane-1".into(), "lane-2".into()])
        .unwrap();
    let items = section["lanes"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    for lane in items {
        let broken = lane["lane_id"] == "lane-1";
        assert_eq!(lane["latest_report_unreadable"], broken, "{lane}");
        assert_eq!(lane["latest_report"] == Value::Null, broken, "{lane}");
    }
    let uncollected = section["uncollected_current"]["lanes"].as_array().unwrap();
    let state = |id: &str| uncollected.iter().find(|l| l["lane_id"] == id).unwrap();
    assert_eq!(state("lane-1")["latest_report_unreadable"], true);
    assert_eq!(state("lane-1")["terminal_for_current_management"], false);
    assert_eq!(state("lane-2")["latest_report_unreadable"], false);
    assert_eq!(state("lane-2")["terminal_for_current_management"], true);
}
