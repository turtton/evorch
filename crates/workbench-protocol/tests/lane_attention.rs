//! Wire form and bounds of the lane attention read model.

use serde_json::json;
use workbench_protocol::ids::{QuestionId, ThreadId};
use workbench_protocol::lane_attention::*;
use workbench_protocol::wire::{Revision, Sequence, UnixMillis};

fn item(kind: LaneAttentionKind) -> LaneAttentionItem {
    LaneAttentionItem {
        id: LaneAttentionItemId::new("item-1").unwrap(),
        lane: LaneId::new("lane-1").unwrap(),
        lead_thread: ThreadId::new("lead-1").unwrap(),
        management_revision: Revision(2),
        revision: Revision(9_007_199_254_740_993),
        kind,
        since: UnixMillis(1_700_000_000_000),
        summary: "needs a decision".into(),
        evidence_refs: vec!["artifact:1".into()],
        available_actions: vec![LaneAttentionAction::Inspect, LaneAttentionAction::Continue],
    }
}

fn every_kind() -> Vec<LaneAttentionKind> {
    let thread = || ThreadId::new("dest-1").unwrap();
    vec![
        LaneAttentionKind::QuestionPending {
            question: QuestionId::new("q-1").unwrap(),
            responder: LaneQuestionResponder::Lead {
                lead_thread: thread(),
            },
            routing_revision: Revision(3),
        },
        LaneAttentionKind::QuestionPending {
            question: QuestionId::new("q-2").unwrap(),
            responder: LaneQuestionResponder::User,
            routing_revision: Revision(1),
        },
        LaneAttentionKind::Blocked {
            report_seq: Sequence(4),
        },
        LaneAttentionKind::Failed {
            report_seq: Sequence(5),
            episode: Some(LaneEpisodeId::new("ep-1").unwrap()),
        },
        LaneAttentionKind::Failed {
            report_seq: Sequence(6),
            episode: None,
        },
        LaneAttentionKind::RestoreFailed {
            destination_thread: thread(),
            failure_ref: "lane_delivery:dest-1".into(),
            attempts: 3,
            suppressed: true,
        },
        LaneAttentionKind::ReadyUnclosed {
            ready_seq: Sequence(7),
            readiness: LaneReadyState::ReviewInProgress,
        },
        LaneAttentionKind::ReadyUnclosed {
            ready_seq: Sequence(8),
            readiness: LaneReadyState::NoEvidence,
        },
        LaneAttentionKind::QuestionCapacityBlocked {
            capacity: LaneQuestionCapacity::Requester,
            limit: 40,
        },
        LaneAttentionKind::WakeSuppressed {
            guard_revision: Revision(11),
        },
        LaneAttentionKind::StopPending {
            destination_thread: thread(),
            pending_count: 18_446_744_073_709_551_615,
        },
        LaneAttentionKind::Stall {
            episode: LaneEpisodeId::new("ep-2").unwrap(),
            classification: LaneStallClassification::SilentDone,
            nudge: LaneNudgeState::Pending,
        },
    ]
}

#[test]
fn every_kind_round_trips_and_validates() {
    for kind in every_kind() {
        let page = LaneAttentionPage {
            items: vec![item(kind)],
            next_cursor: Some(LaneAttentionCursor::new("c".repeat(300)).unwrap()),
            snapshot: LaneAttentionSnapshot::new("a".repeat(64)).unwrap(),
        };
        page.validate().unwrap();
        let wire = serde_json::to_string(&page).unwrap();
        assert_eq!(
            serde_json::from_str::<LaneAttentionPage>(&wire).unwrap(),
            page
        );
    }
}

#[test]
fn the_wire_form_is_tagged_and_carries_u64_as_decimal_strings() {
    let wire = serde_json::to_value(item(LaneAttentionKind::StopPending {
        destination_thread: ThreadId::new("dest-1").unwrap(),
        pending_count: 3,
    }))
    .unwrap();
    assert_eq!(
        wire,
        json!({
            "id": "item-1",
            "lane": "lane-1",
            "lead_thread": "lead-1",
            "management_revision": "2",
            "revision": "9007199254740993",
            "kind": {
                "type": "stop_pending",
                "payload": {"destination_thread": "dest-1", "pending_count": "3"}
            },
            "since": "1700000000000",
            "summary": "needs a decision",
            "evidence_refs": ["artifact:1"],
            "available_actions": ["inspect", "continue"]
        })
    );
    let lead = serde_json::to_value(LaneQuestionResponder::Lead {
        lead_thread: ThreadId::new("lead-1").unwrap(),
    })
    .unwrap();
    assert_eq!(
        lead,
        json!({"type": "lead", "payload": {"lead_thread": "lead-1"}})
    );
    assert_eq!(
        serde_json::to_value(LaneQuestionResponder::User).unwrap(),
        json!({"type": "user"})
    );
}

#[test]
fn unknown_fields_and_malformed_numbers_are_refused() {
    let mut wire = serde_json::to_value(item(LaneAttentionKind::Blocked {
        report_seq: Sequence(1),
    }))
    .unwrap();
    wire["revision"] = json!(5);
    assert!(serde_json::from_value::<LaneAttentionItem>(wire.clone()).is_err());
    wire["revision"] = json!("5");
    wire["extra"] = json!(true);
    assert!(serde_json::from_value::<LaneAttentionItem>(wire).is_err());
}

#[test]
fn ids_and_cursors_are_bounded_at_parse_time() {
    assert!(LaneId::new("").is_err());
    assert!(LaneId::new("x".repeat(129)).is_err());
    assert!(LaneAttentionCursor::new("").is_err());
    assert!(LaneAttentionCursor::new("c".repeat(513)).is_err());
    assert!(LaneAttentionCursor::new("c".repeat(512)).is_ok());
    assert!(serde_json::from_value::<LaneAttentionCursor>(json!("a\nb")).is_err());
}

#[test]
fn pages_and_items_are_bounded() {
    let mut page = LaneAttentionPage {
        items: (0..MAX_LANE_ATTENTION_ITEMS)
            .map(|_| {
                item(LaneAttentionKind::Blocked {
                    report_seq: Sequence(1),
                })
            })
            .collect(),
        next_cursor: None,
        snapshot: LaneAttentionSnapshot::new("s").unwrap(),
    };
    page.validate().unwrap();
    page.items.push(page.items[0].clone());
    assert!(page.validate().is_err());

    let mut long = item(LaneAttentionKind::Blocked {
        report_seq: Sequence(1),
    });
    long.summary = "x".repeat(2048);
    assert!(long.validate().is_err());
    let mut refs = item(LaneAttentionKind::Blocked {
        report_seq: Sequence(1),
    });
    refs.evidence_refs = vec!["r".into(); MAX_LANE_ATTENTION_REFS + 1];
    assert!(refs.validate().is_err());
}

fn blocked(lane: &str, revision: u64) -> LaneAttentionItem {
    let mut entry = item(LaneAttentionKind::Blocked {
        report_seq: Sequence(1),
    });
    entry.lane = LaneId::new(lane).unwrap();
    entry.management_revision = Revision(revision);
    entry
}

fn group(lane: &str, items: usize) -> LaneAttentionGroup {
    LaneAttentionGroup {
        lane: LaneId::new(lane).unwrap(),
        management_revision: Some(Revision(2)),
        items: (0..items).map(|_| blocked(lane, 2)).collect(),
        more: false,
        unreadable: vec![],
    }
}

fn lead_page(groups: Vec<LaneAttentionGroup>) -> LeadAttentionPage {
    LeadAttentionPage {
        groups,
        unlisted: 0,
        next_after: None,
    }
}

// Given: pages of lead attention that break one rule each
// When: they are validated
// Then: each is refused, and the well-formed page and its group bounds are accepted
#[test]
fn a_lead_attention_page_keeps_its_groups_ordered_bounded_and_consistent() {
    lead_page(vec![group("lane-1", 16), group("lane-2", 15)])
        .validate()
        .unwrap();
    let lanes = |count: usize| -> Vec<LaneAttentionGroup> {
        (0..count)
            .map(|n| group(&format!("lane-{n:03}"), 0))
            .collect()
    };
    lead_page(lanes(MAX_LEAD_ATTENTION_LANES))
        .validate()
        .unwrap();

    let refused = |page: LeadAttentionPage| page.validate().is_err();
    assert!(refused(lead_page(vec![
        group("lane-2", 0),
        group("lane-1", 0)
    ])));
    assert!(refused(lead_page(vec![
        group("lane-1", 0),
        group("lane-1", 0)
    ])));
    assert!(refused(lead_page(lanes(MAX_LEAD_ATTENTION_LANES + 1))));
    let mut crowded = lead_page(lanes(MAX_LEAD_ATTENTION_LANES - 4));
    crowded.unlisted = 5;
    assert!(refused(crowded));
    let mut lanes_and_unlisted = lead_page(lanes(MAX_LEAD_ATTENTION_LANES - 5));
    lanes_and_unlisted.unlisted = 5;
    lanes_and_unlisted.validate().unwrap();
    assert!(refused(lead_page(vec![group("lane-1", 17)])));
    // 32 items on one page: two full groups.
    assert!(refused(lead_page(vec![
        group("lane-1", 16),
        group("lane-2", 16)
    ])));

    let mut other_lane = group("lane-1", 1);
    other_lane.items[0].lane = LaneId::new("lane-2").unwrap();
    assert!(refused(lead_page(vec![other_lane])));
    let mut other_revision = group("lane-1", 1);
    other_revision.items[0].management_revision = Revision(3);
    assert!(refused(lead_page(vec![other_revision])));
    let mut no_revision = group("lane-1", 1);
    no_revision.management_revision = None;
    no_revision.unreadable = vec![LaneAttentionSource::Lane];
    assert!(refused(lead_page(vec![no_revision])));
    let mut unnamed = group("lane-1", 0);
    unnamed.management_revision = None;
    assert!(refused(lead_page(vec![unnamed.clone()])));
    unnamed.unreadable = vec![LaneAttentionSource::Lane];
    lead_page(vec![unnamed]).validate().unwrap();
    let mut unsorted = group("lane-1", 0);
    unsorted.unreadable = vec![LaneAttentionSource::Stall, LaneAttentionSource::Report];
    assert!(refused(lead_page(vec![unsorted])));
    let mut repeated = group("lane-1", 0);
    repeated.unreadable = vec![LaneAttentionSource::Report, LaneAttentionSource::Report];
    assert!(refused(lead_page(vec![repeated])));
    let mut hollow_more = group("lane-1", 15);
    hollow_more.more = true;
    assert!(refused(lead_page(vec![hollow_more])));
    let mut full_more = group("lane-1", 16);
    full_more.more = true;
    lead_page(vec![full_more]).validate().unwrap();
}

// Given: a page that passes every count bound but carries 1,024-byte control-character
//   summaries and 8 references of 512 bytes per item
// When: it is validated
// Then: the serialized size is what refuses it
#[test]
fn a_lead_attention_page_is_bounded_by_its_serialized_size() {
    let heavy = |lane: &str| {
        let mut entry = blocked(lane, 2);
        entry.summary = "\u{1}".repeat(1024);
        entry.evidence_refs = vec!["\u{1}".repeat(512); MAX_LANE_ATTENTION_REFS];
        entry
    };
    let mut crowded = group("lane-1", 0);
    crowded.items = (0..MAX_LANE_ATTENTION_GROUP_ITEMS)
        .map(|_| heavy("lane-1"))
        .collect();
    let mut second = group("lane-2", 0);
    second.items = (0..MAX_LEAD_ATTENTION_PAGE_ITEMS - MAX_LANE_ATTENTION_GROUP_ITEMS)
        .map(|_| heavy("lane-2"))
        .collect();
    let page = lead_page(vec![crowded, second]);
    assert!(page.groups.iter().all(|g| g.validate().is_ok()));
    assert!(serde_json::to_vec(&page).unwrap().len() > LEAD_ATTENTION_PAGE_WIRE_MAX_BYTES);
    assert!(page.validate().is_err());
}

fn lane_summary(extra: serde_json::Value) -> workbench_protocol::namespaces::lanes::LaneSummary {
    let mut wire = json!({
        "lane_id": "lane-1", "thread_id": "thread-2", "lead_thread_id": "thread-1",
        "policy": "attached", "management_revision": "3", "brief_revision": "2",
        "objective_preview": "build the thing", "generation": "1", "start": "started",
        "last_activity_at": "1700000000000", "revision": "11"
    });
    wire.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(wire).unwrap()
}

// Given: lane summaries whose report status, sequence, preview and unreadable flag disagree
// When: they are validated
// Then: each disagreement is refused, and a summary without a report or with a consistent one is not
#[test]
fn the_latest_report_fields_of_a_summary_are_present_together() {
    let seq = json!({"latest_report_status": "ready", "latest_report_seq": "4",
        "latest_report_preview": "done"});
    lane_summary(json!({})).validate().unwrap();
    lane_summary(seq.clone()).validate().unwrap();
    lane_summary(json!({"latest_report_unreadable": true}))
        .validate()
        .unwrap();
    assert!(
        lane_summary(json!({"latest_report_status": "ready"}))
            .validate()
            .is_err()
    );
    assert!(
        lane_summary(json!({"latest_report_seq": "4", "latest_report_preview": "done"}))
            .validate()
            .is_err()
    );
    assert!(
        lane_summary(json!({"latest_report_status": "ready", "latest_report_seq": "4"}))
            .validate()
            .is_err()
    );
    let mut unreadable = seq.clone();
    unreadable["latest_report_unreadable"] = json!(true);
    assert!(lane_summary(unreadable).validate().is_err());
    let mut long = seq;
    long["latest_report_preview"] = json!("p".repeat(257));
    assert!(lane_summary(long).validate().is_err());
}
