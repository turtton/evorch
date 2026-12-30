use event_bus::{AgentMessage, AgentMessageKind};

use super::*;

fn message(sender: &str) -> QueuedMessage {
    QueuedMessage::explicit(AgentMessage {
        message_id: format!("msg-{sender}"),
        sender_run_id: sender.into(),
        recipient_run_id: "run-1".into(),
        kind: AgentMessageKind::Send,
        content: "note".into(),
        reply_to: None,
    })
}

fn record() -> WakeRecord {
    WakeRecord::start(true, WAKE_ID_CAP, false)
}

fn run_ref(n: u32) -> WakeRef {
    WakeRef::Run {
        run_id: format!("run-{n}"),
    }
}

fn run_key(n: u32) -> Option<ExplicitKey> {
    ExplicitKey::of(&AskRef::Run {
        run_id: format!("run-{n}"),
    })
}

/// What an ask with no explicit ref would store.
fn stored(record: &WakeRecord) -> WakeAttachment {
    record.attach(&[]).1.unwrap()
}

// Given: a lane report, a message and a reminder, each captured twice
// When: they are attached
// Then: each is one source, in the order first seen
#[test]
fn sources_are_deduplicated_and_keep_their_first_seen_order() {
    let mut record = record();
    record.note_lane_report("lane-1", Some(2));
    record.note_message(&message("run-7"));
    record.note_reminder("reminder-1");
    record.note_lane_report("lane-1", Some(2));
    record.note_message(&message("run-7"));
    record.note_reminder("reminder-1");
    record.note_lane_report("lane-1", Some(3));
    record.note_message(&message("runtime"));

    let attached = stored(&record);
    assert_eq!(
        attached.refs,
        [
            WakeRef::LaneReport {
                lane_id: "lane-1".into(),
                seq: 2
            },
            run_ref(7),
            WakeRef::Reminder {
                id: "reminder-1".into()
            },
            WakeRef::LaneReport {
                lane_id: "lane-1".into(),
                seq: 3
            },
        ]
    );
    assert_eq!(
        (attached.omitted, attached.total, attached.overflow),
        (0, 4, false)
    );
}

#[test]
fn a_disabled_record_captures_nothing() {
    let mut record = WakeRecord::start(false, WAKE_ID_CAP, true);
    record.note_lane_report("lane-1", Some(1));
    record.note_message(&message("run-7"));
    record.note_reminder("reminder-1");
    record.note_lane_report("", None);
    assert!(record.seen.is_empty() && !record.overflow);
    assert_eq!(record.attach(&[run_key(7)]), (vec![false], None));
}

// Given: the cap's worth of sources
// When: one more distinct source arrives, then repeats of kept and dropped ones
// Then: the total stays a lower bound of the cap and one
#[test]
fn above_the_cap_the_total_is_a_lower_bound() {
    let mut record = record();
    for n in 0..256 {
        record.note_message(&message(&format!("run-{n}")));
    }
    assert!(!record.overflow);
    record.note_message(&message("run-0"));
    assert!(!record.overflow);
    for _ in 0..2 {
        record.note_message(&message("run-256"));
        record.note_message(&message("run-255"));
        let attached = stored(&record);
        assert_eq!(
            (attached.total, attached.omitted, attached.overflow),
            (257, 248, true)
        );
    }
}

#[test]
fn explicit_refs_that_also_woke_are_marked_and_left_out_of_the_wake_refs() {
    let mut twelve = record();
    for n in 1..=12 {
        twelve.note_message(&message(&format!("run-{n}")));
    }
    let (also_woke, attached) = twelve.attach(&[run_key(11)]);
    let attached = attached.unwrap();
    assert_eq!(also_woke, [true]);
    assert_eq!(attached.refs, (1..=8).map(run_ref).collect::<Vec<_>>());
    assert_eq!((attached.omitted, attached.total), (3, 12));

    let (also_woke, attached) = twelve.attach(&(5..=12).map(run_key).collect::<Vec<_>>());
    let attached = attached.unwrap();
    assert_eq!(also_woke, [true; 8]);
    assert_eq!(attached.refs, (1..=4).map(run_ref).collect::<Vec<_>>());
    assert_eq!((attached.omitted, attached.total), (0, 12));

    let artifact = ExplicitKey::of(&AskRef::Artifact { id: "a".into() });
    let task = ExplicitKey::of(&AskRef::PlanTask {
        task_id: "t".into(),
    });
    let report = ExplicitKey::of(&AskRef::LaneReport {
        lane_id: "lane-1".into(),
        seq: 3,
    });
    let explicit = [artifact, run_key(9), task, report];
    let mut both = record();
    both.note_message(&message("run-9"));
    both.note_lane_report("lane-1", Some(3));
    let (also_woke, attached) = both.attach(&explicit);
    assert_eq!(also_woke, [false, true, false, true]);
    assert!(attached.unwrap().refs.is_empty());
    let mut report_only = record();
    report_only.note_lane_report("lane-1", Some(3));
    assert_eq!(report_only.attach(&explicit).0, [false, false, false, true]);

    assert_eq!(record().attach(&[run_key(1)]), (vec![false], None));
}

// Refs are stored and deduplicated as text, so only the canonical spelling is matched.
#[test]
fn only_a_canonically_spelled_run_ref_can_name_a_source() {
    let run = "run-01mb2jhk8tx3mh1nabz25d6a84";
    let key = |run_id: &str| {
        ExplicitKey::of(&AskRef::Run {
            run_id: run_id.into(),
        })
    };
    assert!(key(run).is_some());
    assert_eq!(key(&format!("run-{}", run[4..].to_uppercase())), None);
    assert_eq!(key("run-007"), None);
}

#[test]
fn storage_and_runtime_agree_on_the_canonical_spelling_of_a_run_id() {
    let generated = "run-01mb2jhk8tx3mh1nabz25d6a84";
    let uppercase = format!("run-{}", generated[4..].to_uppercase());
    for text in [
        "run-0",
        "run-7",
        "run-18446744073709551615",
        "run-007",
        "run-18446744073709551616",
        generated,
        &uppercase,
        "run-81mb2jhk8tx3mh1nabz25d6a84",
        "run-00000000000000000000000001",
        "run-",
        "run-1a",
        "run-01mb2jhk8tx3mh1nabz25d6a8i",
        "run-01mb2jhk8tx3mh1nabz25d6a8l",
        "run-01mb2jhk8tx3mh1nabz25d6a8o",
        "run-01mb2jhk8tx3mh1nabz25d6a8u",
    ] {
        assert_eq!(
            storage::question_refs::canonical_run_id(text),
            text.parse::<RunId>().is_ok_and(|id| id.to_string() == text),
            "{text}"
        );
    }
}

#[test]
fn a_new_period_starts_empty_and_complete() {
    let mut record = WakeRecord::start(true, 1, true);
    record.note_message(&message("run-1"));
    record.note_message(&message("run-2"));
    let attached = stored(&record);
    assert!(attached.overflow && attached.incomplete);
    record.end_period();
    assert_eq!(record.attach(&[]), (vec![], None));
    record.note_message(&message("run-2"));
    let attached = stored(&record);
    assert_eq!(attached.refs, [run_ref(2)]);
    assert!(!attached.overflow && !attached.incomplete);
}

#[test]
fn a_source_that_cannot_be_stored_only_marks_the_overflow() {
    let long = "a".repeat(129);
    let cases: [&dyn Fn(&mut WakeRecord); 4] = [
        &|record| record.note_lane_report(&long, Some(1)),
        &|record| record.note_lane_report("lane-1", Some(0)),
        &|record| record.note_lane_report("lane-1", None),
        &|record| record.note_reminder(""),
    ];
    for note in cases {
        let mut record = record();
        note(&mut record);
        let attached = stored(&record);
        assert!(attached.refs.is_empty());
        assert_eq!((attached.total, attached.overflow), (1, true));
    }
}

#[test]
fn the_record_is_small() {
    assert!(std::mem::size_of::<WakeTarget>() <= 48);
    assert_eq!(WAKE_ID_CAP, 256);
}

#[test]
fn a_period_ends_only_at_a_real_turn_end_with_nothing_blocking() {
    assert!(period_ends(true, true));
    assert!(!period_ends(true, false));
    assert!(!period_ends(false, true));
    assert!(!period_ends(false, false));
}
