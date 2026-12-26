//! Typed artifact references of lane reports: what an earlier build stored is read as it was,
//! and a report that cannot be decoded is left out by itself, counted by its sequence, wherever
//! a read finds it (the question context, the history window, a cluster lane's listing).
use super::*;
use storage::lane_control::LaneAttentionKind;

/// What an earlier build stored: plain strings.
const LEGACY: &str = r#"["artifact:one","https://example.test/pull/1"]"#;
/// A well-formed value of the wrong type: it does not decode as any reference.
const MISMATCH: &str = r#"[{"kind":"pull_request","repo":"o/n","number":"7"}]"#;
const TYPED: &str = r#"[{"kind":"pull_request","repo":"turtton/evorch","number":1930},{"kind":"path","path":"out/report.html"}]"#;

/// Writes a report row as given, the way a build of any age would have: the ledger's own append
/// refuses a value of the wrong form, so a damaged or older row is written directly.
fn put(f: &Fixture, seq: u64, artifact_refs: &str, question_refs: &str, at_ns: i64) {
    let conn = f.sql();
    conn.execute(
        "INSERT INTO lane_reports(lane_id,report_seq,management_revision,brief_revision,status,\
             summary,artifact_refs_json,needs_human,question_refs_json,producer,created_at_ns) \
         SELECT lane_id,?1,management_revision,brief_revision,'ready','s',?2,0,?3,'lane_agent',?4 \
         FROM lanes WHERE lane_id='lane-1'",
        rusqlite::params![seq, artifact_refs, question_refs, at_ns],
    )
    .unwrap();
    conn.execute(
        "UPDATE lanes SET latest_report_seq=?1 WHERE lane_id='lane-1'",
        [seq],
    )
    .unwrap();
}

fn stored(f: &Fixture, seq: u64) -> String {
    f.sql()
        .query_row(
            "SELECT artifact_refs_json FROM lane_reports WHERE lane_id='lane-1' AND report_seq=?1",
            [seq],
            |row| row.get(0),
        )
        .unwrap()
}

fn text(value: &str) -> LaneReportArtifactRef {
    LaneReportArtifactRef::Text(value.into())
}

fn seqs(reports: &[LaneReport]) -> Vec<u64> {
    reports.iter().map(|report| report.report_seq).collect()
}

// Given: a report an earlier build stored with plain string references
// When: every read path returns it, a typed report is appended next to it and the lane is listed
// Then: the strings are read as text and written back byte for byte, a typed row keeps its
//       exact JSON, and no read rewrites a row
#[test]
fn a_report_an_earlier_build_stored_is_read_as_text_and_never_rewritten() {
    let f = Fixture::new();
    started(&f);
    put(&f, 1, LEGACY, "[]", 3);

    let report = f.h().lane_report("lane-1", 1).unwrap().unwrap();
    assert_eq!(
        report.artifact_refs,
        [text("artifact:one"), text("https://example.test/pull/1")]
    );
    assert_eq!(
        serde_json::to_string(&report.artifact_refs).unwrap(),
        LEGACY
    );
    assert_eq!(
        f.h().lane_reports("lane-1", 0, 10).unwrap().reports,
        [report]
    );

    let mut typed = self::report(LaneStatus::Ready);
    typed.artifact_refs = vec![
        LaneArtifactRef::PullRequest {
            repo: "turtton/evorch".into(),
            number: 1930,
        },
        LaneArtifactRef::Path {
            path: "out/report.html".into(),
        },
    ];
    let appended = f.h().append_lane_report("lane-1", 1, typed, 4).unwrap();
    assert_eq!(appended.report.report_seq, 2);
    assert_eq!(stored(&f, 2), TYPED);
    assert_eq!(
        f.h()
            .lane_report("lane-1", 2)
            .unwrap()
            .unwrap()
            .artifact_refs,
        [
            LaneReportArtifactRef::Typed(LaneArtifactRef::PullRequest {
                repo: "turtton/evorch".into(),
                number: 1930
            }),
            LaneReportArtifactRef::Typed(LaneArtifactRef::Path {
                path: "out/report.html".into()
            }),
        ]
    );

    f.h().lane_list(list_request(None)).unwrap();
    assert_eq!(stored(&f, 1), LEGACY);
}

fn list_request(cursor: Option<String>) -> LaneListRequest {
    LaneListRequest {
        lead_thread_id: "lead".into(),
        policy: None,
        cursor,
        limit: LANE_LIST_PAGE_MAX,
        include_closed: false,
    }
}

/// The group of two questions asked at 50 ns by `lane-1`'s root, routed to its lead; the ids of
/// its questions.
fn ask(f: &Fixture) -> (String, Vec<String>) {
    let batch = UserQuestion::new_group(
        "ctx",
        "run-1",
        "run-1",
        "chat:Orchestrator:thread-1",
        "which target",
        50,
        (0..2)
            .map(|i| event_bus::QuestionPrompt {
                heading: format!("scope {i}"),
                body: format!("choose scope {i}"),
                options: vec![],
                blocking: true,
            })
            .collect(),
    );
    let group_id = batch[0].group_id.clone();
    let ids = batch.iter().map(|q| q.id.clone()).collect();
    f.h()
        .create_lane_questions(
            "lane-1".into(),
            batch,
            QuestionRequester {
                run_id: "run-1".into(),
                root_run_id: "run-1".into(),
                thread_id: "thread-1".into(),
            },
            LaneDeliveryBinding::Bound,
            2,
        )
        .unwrap();
    (group_id, ids)
}

/// Six reports around the question group: three before it (10, 20, 30 ns), three after
/// (60, 70, 80 ns); the last names the first question. `damaged` replaces the artifact or
/// question references of the given sequences.
fn six(f: &Fixture, question: &str, damaged: &[(u64, &str, &str)]) {
    for seq in 1..=6_u64 {
        let (artifact, question_refs) = damaged
            .iter()
            .find(|(damaged_seq, _, _)| *damaged_seq == seq)
            .map_or_else(
                || {
                    let refs = if seq == 6 {
                        format!(r#"["{question}"]"#)
                    } else {
                        "[]".into()
                    };
                    (if seq == 1 { LEGACY } else { TYPED }, refs)
                },
                |(_, artifact, refs)| (*artifact, (*refs).to_owned()),
            );
        let at_ns = [10, 20, 30, 60, 70, 80][usize::try_from(seq - 1).unwrap()];
        put(f, seq, artifact, &question_refs, at_ns);
    }
}

// Given: a question group and the reports around it, all readable
// When: the context of the group is read
// Then: the latest before it, the first after it and the one naming a question are each once
#[test]
fn the_context_of_a_group_holds_the_reports_before_after_and_naming_it() {
    let f = Fixture::new();
    started(&f);
    let (group, ids) = ask(&f);
    six(&f, &ids[0], &[]);

    let found = f.db().question_group_reports(&group).unwrap().unwrap();
    assert_eq!(
        found
            .reports
            .iter()
            .map(|row| (row.report.report_seq, row.after, row.explicit))
            .collect::<Vec<_>>(),
        [
            (1, false, false),
            (2, false, false),
            (3, false, false),
            (4, true, false),
            (5, true, false),
            (6, true, true)
        ]
    );
    assert!(found.unreadable.is_empty());
    assert_eq!(found.lane_thread_id, "thread-1");
}

// Given: reports around a group, one with a value of the wrong type, one whose question
//        references are not JSON, and one that is both found after the group and naming it
// When: the context is read
// Then: the readable reports are returned, each unreadable sequence is listed once and the
//       read does not fail
#[test]
fn the_context_of_a_group_leaves_out_each_unreadable_report_once_and_keeps_the_rest() {
    let f = Fixture::new();
    started(&f);
    let (group, ids) = ask(&f);
    six(
        &f,
        &ids[0],
        &[
            (2, MISMATCH, "[]"),
            (5, TYPED, "not json"),
            (6, MISMATCH, &format!(r#"["{}"]"#, ids[0])),
        ],
    );

    let found = f.db().question_group_reports(&group).unwrap().unwrap();
    assert_eq!(
        found
            .reports
            .iter()
            .map(|row| row.report.report_seq)
            .collect::<Vec<_>>(),
        [1, 3, 4]
    );
    assert_eq!(found.unreadable, [2, 5, 6]);
    assert!(found.reports.iter().all(|row| !row.explicit));
}

// Given: a database failure, and not a stored value, in the report rows
// When: the context, the history and the exact read are made
// Then: each fails; only a value that cannot be decoded is isolated, and a busy database is not
#[test]
fn a_database_failure_is_never_taken_for_an_unreadable_report() {
    let f = Fixture::new();
    started(&f);
    let (group, ids) = ask(&f);
    six(&f, &ids[0], &[]);
    f.sql()
        .execute_batch("ALTER TABLE lane_reports RENAME COLUMN question_refs_json TO x;")
        .unwrap();

    let db = f.db();
    for error in [
        db.question_group_reports(&group).unwrap_err(),
        db.lane_reports("lane-1", 0, 10).unwrap_err(),
        db.lane_report("lane-1", 1).unwrap_err(),
    ] {
        assert!(!error.is_data_decode_error(), "{error:?}");
    }
    let busy = StorageError::Sqlite(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        None,
    ));
    assert!(!busy.is_data_decode_error());
}

// Given: sequences 1 and 3 readable and 2 holding a value of the wrong type
// When: the history is read in windows, and each sequence is read exactly
// Then: a window lists the sequences it could not read and says where it ended; an exact read
//       of the damaged sequence is an error and never another report
#[test]
fn a_history_window_lists_what_it_could_not_read_and_an_exact_read_never_substitutes() {
    let f = Fixture::new();
    started(&f);
    put(&f, 1, TYPED, "[]", 1);
    put(&f, 2, MISMATCH, "[]", 2);
    put(&f, 3, LEGACY, "[]", 3);
    let h = f.h();

    let all = h.lane_reports("lane-1", 0, 20).unwrap();
    assert_eq!(seqs(&all.reports), [1, 3]);
    assert_eq!(all.unreadable, [2]);
    assert_eq!(all.last_seq(), Some(3));

    let window = h.lane_reports("lane-1", 1, 1).unwrap();
    assert!(window.reports.is_empty());
    assert_eq!(window.unreadable, [2]);
    assert_eq!(window.last_seq(), Some(2));

    assert!(
        h.lane_report("lane-1", 2)
            .unwrap_err()
            .is_data_decode_error()
    );
    assert_eq!(h.lane_report("lane-1", 3).unwrap().unwrap().report_seq, 3);
    assert_eq!(h.lane_report("lane-1", 4).unwrap(), None);
    assert_eq!(h.lane_reports("lane-1", 3, 20).unwrap().last_seq(), None);

    f.sql()
        .execute_batch("ALTER TABLE lane_reports RENAME COLUMN artifact_refs_json TO x;")
        .unwrap();
    assert!(
        !h.lane_reports("lane-1", 0, 20)
            .unwrap_err()
            .is_data_decode_error()
    );
}

// Given: a Ready whose references are typed, and later an earlier build's strings
// When: the lead's attention list is read
// Then: the item's evidence names each reference as one line of text
#[test]
fn attention_names_each_reference_as_one_line_of_text() {
    let f = Fixture::new();
    started(&f);
    let mut ready = report(LaneStatus::Ready);
    ready.artifact_refs = vec![
        LaneArtifactRef::PullRequest {
            repo: "turtton/evorch".into(),
            number: 1930,
        },
        LaneArtifactRef::Path {
            path: "out/report.html".into(),
        },
        LaneArtifactRef::Artifact {
            id: format!("artifact-{}", "a".repeat(32)),
        },
        LaneArtifactRef::Url {
            url: "https://example.test/a".into(),
        },
    ];
    f.h().append_lane_report("lane-1", 1, ready, 3).unwrap();
    let evidence = |f: &Fixture| {
        f.h()
            .lane_attention(filter(), None, 20)
            .unwrap()
            .items
            .into_iter()
            .find(|item| matches!(item.kind, LaneAttentionKind::ReadyUnclosed { .. }))
            .unwrap()
            .evidence_refs
    };
    assert_eq!(
        evidence(&f),
        [
            "turtton/evorch#1930".to_owned(),
            "out/report.html".to_owned(),
            format!("artifact-{}", "a".repeat(32)),
            "https://example.test/a".to_owned(),
        ]
    );
    put(&f, 2, LEGACY, "[]", 4);
    assert_eq!(
        evidence(&f),
        [
            "artifact:one".to_owned(),
            "https://example.test/pull/1".to_owned()
        ]
    );
}
