//! The wake sources stored with a group, beside its explicit references.
use crate::question_refs::{WakeAttachment, WakeRef, WakeSummary, canonical_run_id};

use super::*;

fn requester() -> QuestionRequester {
    QuestionRequester {
        run_id: "run-1".into(),
        root_run_id: "run-1".into(),
        thread_id: "thread-1".into(),
    }
}

fn run(run_id: &str) -> AskRef {
    AskRef::Run {
        run_id: run_id.into(),
    }
}

/// Three listed sources and two more, beside `named_and_woke` explicit ones.
fn attachment(named_and_woke: u32) -> WakeAttachment {
    WakeAttachment {
        refs: vec![
            WakeRef::Run {
                run_id: "run-7".into(),
            },
            WakeRef::Reminder { id: "rem-1".into() },
            WakeRef::LaneReport {
                lane_id: "lane-9".into(),
                seq: 3,
            },
        ],
        omitted: 2,
        total: named_and_woke + 5,
        overflow: false,
        incomplete: true,
    }
}

impl Fixture {
    fn woken(
        &self,
        thread: &str,
        questions: &[UserQuestion],
        refs: Vec<(AskRef, QuestionRefOrigin)>,
        wake: Option<WakeAttachment>,
    ) -> Result<CreatedGroup, StorageError> {
        self.h().create_user_question_group(
            questions.to_vec(),
            Some(AskExtras {
                asking_thread: thread.into(),
                caller_run: questions[0].run_id.clone(),
                refs,
                supersedes: None,
                wake,
            }),
        )
    }

    /// The same on the lane path, for the lane root `run-1`.
    fn lane_woken(
        &self,
        questions: &[UserQuestion],
        refs: Vec<(AskRef, QuestionRefOrigin)>,
        wake: Option<WakeAttachment>,
    ) -> Result<LaneQuestionCreated<Vec<UserQuestion>>, StorageError> {
        self.h().create_lane_question_group(
            "lane-1".into(),
            questions.to_vec(),
            requester(),
            LaneDeliveryBinding::Unbound,
            3,
            Some(AskExtras {
                asking_thread: "thread-1".into(),
                caller_run: "run-1".into(),
                refs,
                supersedes: None,
                wake,
            }),
        )
    }
}

#[test]
fn wake_sources_follow_the_explicit_refs_and_the_counts_follow_the_group() {
    let f = Fixture::new();
    f.artifact(ARTIFACT, "lead");
    let seq = f.report(1);
    let asked = group("lead-root", "woken", 2);
    let report = AskRef::LaneReport {
        lane_id: "lane-1".into(),
        seq,
    };
    f.woken(
        "lead",
        &asked,
        vec![
            (report, QuestionRefOrigin::LeadAndWake),
            (
                AskRef::Artifact {
                    id: ARTIFACT.into(),
                },
                QuestionRefOrigin::Lead,
            ),
        ],
        Some(attachment(1)),
    )
    .unwrap();

    let db = f.db();
    let stored = db.question_group_refs(&asked[0].group_id).unwrap();
    assert_eq!((stored.skipped, stored.beyond), (0, false));
    assert_eq!(
        stored
            .refs
            .iter()
            .map(|entry| (entry.position, entry.origin, entry.target.kind()))
            .collect::<Vec<_>>(),
        [
            (0, QuestionRefOrigin::LeadAndWake, "lane_report"),
            (1, QuestionRefOrigin::Lead, "artifact"),
            (2, QuestionRefOrigin::Wake, "run"),
            (3, QuestionRefOrigin::Wake, "reminder"),
            (4, QuestionRefOrigin::Wake, "lane_report"),
        ]
    );
    assert_eq!(
        stored.refs[3].target,
        QuestionRefTarget::Reminder { id: "rem-1".into() }
    );
    let summary = db.question_wake_summary(&asked[0].group_id).unwrap();
    assert_eq!(
        (summary.value, summary.skipped),
        (
            Some(WakeSummary {
                omitted: 2,
                total: 6,
                overflow: false,
                incomplete: true,
            }),
            0
        )
    );
    assert_eq!(
        db.question_wake_summary("qgroup-unknown").unwrap().value,
        None
    );

    f.sql()
        .execute("DELETE FROM user_questions WHERE id=?1", [&asked[0].id])
        .unwrap();
    assert_eq!(f.count("user_question_refs"), 0);
    assert_eq!(f.count("user_question_wake"), 0);
}

#[test]
fn an_inconsistent_attachment_writes_nothing() {
    let f = Fixture::new();
    f.artifact(ARTIFACT, "lead");
    let none = WakeAttachment::default;
    let listed = |source: WakeRef| WakeAttachment {
        refs: vec![source],
        total: 1,
        ..none()
    };
    let lead = |named: AskRef| vec![(named, QuestionRefOrigin::Lead)];
    let both = |named: AskRef| vec![(named, QuestionRefOrigin::LeadAndWake)];
    type Refused = (Vec<(AskRef, QuestionRefOrigin)>, Option<WakeAttachment>);
    let mut refused: Vec<Refused> = vec![
        (
            vec![(run("lead-root"), QuestionRefOrigin::Wake)],
            Some(none()),
        ),
        (both(run("lead-root")), None),
        (
            both(AskRef::Artifact {
                id: ARTIFACT.into(),
            }),
            Some(WakeAttachment { total: 1, ..none() }),
        ),
        // The counts do not add up.
        (
            lead(run("lead-root")),
            Some(WakeAttachment { total: 1, ..none() }),
        ),
        (both(run("lead-root")), Some(none())),
        (
            vec![],
            Some(WakeAttachment {
                overflow: true,
                ..none()
            }),
        ),
        (
            vec![],
            Some(WakeAttachment {
                refs: (0..9)
                    .map(|i| WakeRef::Reminder {
                        id: format!("rem-{i}"),
                    })
                    .collect(),
                total: 9,
                ..none()
            }),
        ),
    ];
    for source in [
        WakeRef::Run {
            run_id: "RUN-1".into(),
        },
        WakeRef::Run {
            run_id: "run-007".into(),
        },
        WakeRef::Reminder { id: String::new() },
        WakeRef::Reminder {
            id: "a".repeat(129),
        },
        WakeRef::Reminder { id: "a b".into() },
        WakeRef::LaneReport {
            lane_id: "lane-1".into(),
            seq: 0,
        },
    ] {
        refused.push((vec![], Some(listed(source))));
    }
    let before = f.dump();
    for (refs, wake) in refused {
        let asked = group("lead-root", "bad", 1);
        let result = f.woken("lead", &asked, refs.clone(), wake.clone());
        assert!(
            matches!(&result, Err(StorageError::Serialization(why)) if why == "wake attachment"),
            "{refs:?} {wake:?}: {result:?}"
        );
        assert_eq!(f.dump(), before, "{refs:?} {wake:?}");
    }
    let result = f.lane_woken(
        &group("run-1", "lanebad", 1),
        both(run("run-1")),
        Some(none()),
    );
    assert!(
        matches!(&result, Err(StorageError::Serialization(why)) if why == "wake attachment"),
        "{result:?}"
    );
    assert_eq!(f.dump(), before);
}

#[test]
fn a_capacity_block_writes_no_wake_data_on_either_path() {
    let full = |run: &str| {
        let f = Fixture::new();
        for i in 0..32 {
            f.ask(&group(run, &format!("fill{i}"), 1));
        }
        f
    };
    let f = full("lead-root");
    let refused = f.woken(
        "lead",
        &group("lead-root", "over", 1),
        vec![],
        Some(attachment(0)),
    );
    assert!(matches!(refused, Err(StorageError::QuestionCapacity(_))));
    assert_eq!(f.count("user_question_refs"), 0);
    assert_eq!(f.count("user_question_wake"), 0);

    let f = full("run-1");
    let blocked = f
        .lane_woken(&group("run-1", "laneover", 1), vec![], Some(attachment(0)))
        .unwrap();
    assert!(matches!(blocked, LaneQuestionCreated::CapacityBlocked(_)));
    assert_eq!(f.count("user_question_refs"), 0);
    assert_eq!(f.count("user_question_wake"), 0);
}

#[test]
fn a_lane_replay_compares_what_was_named_and_keeps_the_first_wake_data() {
    let f = Fixture::new();
    let asked = group("run-1", "replayed", 1);
    let named = |origin| vec![(run("run-1"), origin)];
    let created = f
        .lane_woken(
            &asked,
            named(QuestionRefOrigin::LeadAndWake),
            Some(attachment(1)),
        )
        .unwrap();
    assert!(matches!(created, LaneQuestionCreated::Created(_)));
    assert_eq!(f.count("user_question_refs"), 4);
    let before = f.dump();

    for (refs, wake) in [
        (named(QuestionRefOrigin::LeadAndWake), Some(attachment(1))),
        (named(QuestionRefOrigin::Lead), None),
        (
            named(QuestionRefOrigin::Lead),
            Some(WakeAttachment {
                total: 1,
                overflow: true,
                ..Default::default()
            }),
        ),
    ] {
        let replayed = f.lane_woken(&asked, refs, wake).unwrap();
        assert!(matches!(replayed, LaneQuestionCreated::Created(_)));
        assert_eq!(f.dump(), before);
    }
    for refs in [vec![], vec![(run("lead-root"), QuestionRefOrigin::Lead)]] {
        let changed = f.lane_woken(&asked, refs, Some(attachment(0)));
        assert!(changed.is_err(), "{changed:?}");
        assert_eq!(f.dump(), before);
    }
}

#[test]
fn an_unreadable_wake_row_fails_alone_and_other_errors_propagate() {
    let f = Fixture::new();
    let asked = group("lead-root", "asked", 1);
    f.woken("lead", &asked, vec![], Some(attachment(0)))
        .unwrap();
    f.sql()
        .execute_batch(
            "UPDATE user_question_wake SET total='x';
             UPDATE user_question_refs SET origin='someone' WHERE position=0;
             UPDATE user_question_refs SET kind='something' WHERE position=1;",
        )
        .unwrap();
    let db = f.db();
    let summary = db.question_wake_summary(&asked[0].group_id).unwrap();
    assert_eq!((summary.value, summary.skipped), (None, 1));
    let refs = db.question_group_refs(&asked[0].group_id).unwrap();
    assert_eq!(
        (
            refs.refs.iter().map(|r| r.position).collect::<Vec<_>>(),
            refs.skipped
        ),
        (vec![2], 2)
    );
    drop(db);

    // A rollback journal lets a second connection's write lock refuse the read.
    let Fixture {
        _dir,
        config,
        storage,
    } = f;
    storage.close();
    let db = Database::open(&config).unwrap();
    db.conn
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    db.conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let writer = Connection::open(&config.db_path).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
    for error in [
        db.question_wake_summary(&asked[0].group_id).unwrap_err(),
        db.question_group_refs(&asked[0].group_id).unwrap_err(),
    ] {
        assert!(!error.is_data_decode_error(), "{error:?}");
        assert!(error.to_string().contains("locked"), "{error:?}");
    }
}

#[test]
fn only_the_canonical_spelling_of_a_run_id_is_accepted() {
    for canonical in [
        "run-0",
        "run-7",
        "run-18446744073709551615",
        "run-01mb2jhk8tx3mh1nabz25d6a84",
    ] {
        assert!(canonical_run_id(canonical), "{canonical}");
    }
    for other in [
        "run-007",
        "run-18446744073709551616",
        "run-01MB2JHK8TX3MH1NABZ25D6A84",
        "run-81mb2jhk8tx3mh1nabz25d6a84",
        "run-00000000000000000000000001",
        "run-",
        "run-1a",
        "run-01mb2jhk8tx3mh1nabz25d6a8u",
        "RUN-1",
        "1",
    ] {
        assert!(!canonical_run_id(other), "{other}");
    }
}
