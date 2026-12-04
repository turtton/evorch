use super::attempts::Fixture;
use super::*;
use crate::learning_jobs::LearningAttemptChange as C;
use crate::management::{CasOutcome, CasRefusal, Denial, MemoryOp};
use crate::memory::{Lesson, LessonScope, MemoryStatus};

fn seed(f: &Fixture, id: &str, scope: LessonScope, project: &str, favorite: bool) -> u64 {
    let lesson = Lesson {
        id: id.into(),
        task_id: "seed".into(),
        project: project.into(),
        content: format!("existing guidance {id}"),
        evidence: "[\"seed#1\"]".into(),
        scope,
    };
    let writer = f.storage.handle();
    writer.append_lesson(&lesson).unwrap();
    writer.validate_lesson(id, &lesson.evidence).unwrap();
    writer.promote_lesson(id).unwrap();
    if favorite {
        writer.set_lesson_favorite(id, true).unwrap();
    }
    f.db().memory_revision(id).unwrap()
}

fn source(f: &Fixture, id: &str) -> LessonSourceRef {
    LessonSourceRef {
        id: id.into(),
        revision: f.db().memory_revision(id).unwrap(),
    }
}

fn replacement(slot: usize, scope: LessonScope) -> Lesson {
    Lesson {
        id: format!("project:job:op{slot}"),
        task_id: "job".into(),
        project: "project".into(),
        content: format!("current guidance {slot}"),
        evidence: "[\"lesson:a@1\"]".into(),
        scope,
    }
}

fn operation(
    kind: LessonOperationKind,
    sources: Vec<LessonSourceRef>,
    new: Option<Lesson>,
) -> LessonOperation {
    LessonOperation {
        kind,
        sources,
        replacement: new,
        reason: "duplicate of a current rule".into(),
        file: None,
    }
}

fn decision(status: MemoryStatus) -> LearningReviewDecision {
    LearningReviewDecision {
        status,
        rationale: "sources read, conditions preserved".into(),
    }
}

/// Starts a job, stages `operations` (no added lessons) and returns once they are staged.
fn staged(f: &Fixture, operations: Vec<LessonOperation>) {
    f.admit();
    f.start();
    f.change(C::ExtractionReady(Vec::new()));
    f.change(C::StageOperations(operations));
}

fn reviewed(f: &Fixture, decisions: Vec<LearningReviewDecision>) {
    f.change(C::BindRun {
        run: "review".into(),
        review: true,
    });
    f.change(C::ReviewReady(decisions));
}

fn status_of(f: &Fixture, id: &str) -> MemoryStatus {
    f.db().memory_entry(id).unwrap().unwrap().status
}

fn publish(f: &Fixture) -> bool {
    let key = f.job().key();
    f.storage
        .handle()
        .write_learning_attempt(
            LearningAttemptWrite {
                key,
                change: C::Publish,
            },
            day(2),
        )
        .unwrap()
}

#[test]
fn reviewed_retire_replace_and_merge_apply_together_and_keep_every_history_row() {
    let f = Fixture::new();
    for id in ["s1", "s2", "s3", "s4"] {
        seed(&f, id, LessonScope::Project, "project", false);
    }
    let history_before: Vec<_> = ["s1", "s2", "s3", "s4"]
        .map(|id| f.db().memory_history(id).unwrap())
        .into();
    staged(
        &f,
        vec![
            operation(LessonOperationKind::Retire, vec![source(&f, "s1")], None),
            operation(
                LessonOperationKind::Replace,
                vec![source(&f, "s2")],
                Some(replacement(2, LessonScope::Project)),
            ),
            operation(
                LessonOperationKind::Merge,
                vec![source(&f, "s3"), source(&f, "s4")],
                Some(replacement(3, LessonScope::Project)),
            ),
        ],
    );
    reviewed(&f, vec![decision(MemoryStatus::Promoted); 3]);
    assert!(publish(&f));

    for id in ["s1", "s2", "s3", "s4"] {
        assert_eq!(status_of(&f, id), MemoryStatus::Retired, "{id}");
    }
    for id in ["project:job:op2", "project:job:op3"] {
        assert_eq!(status_of(&f, id), MemoryStatus::Promoted, "{id}");
    }
    // The next run's memory holds exactly the two new lessons.
    let active: Vec<_> = f
        .db()
        .boundary_memory("project")
        .unwrap()
        .into_iter()
        .map(|entry| entry.lesson.id)
        .collect();
    assert_eq!(active.len(), 2);
    assert!(active.contains(&"project:job:op2".to_owned()));
    assert!(active.contains(&"project:job:op3".to_owned()));
    // Append-only: the history before is a prefix of the history after, with the same bodies.
    for (id, before) in ["s1", "s2", "s3", "s4"].iter().zip(history_before) {
        let after = f.db().memory_history(id).unwrap();
        assert_eq!(after.len(), before.len() + 1, "{id}");
        assert_eq!(after[..before.len()], before[..], "{id}");
        assert_eq!(
            after.last().unwrap().lesson.content,
            before[0].lesson.content
        );
    }
    let audit = f
        .db()
        .learning_publication_operations("job")
        .unwrap()
        .unwrap();
    assert!(audit.iter().all(|a| a.outcome == OperationOutcome::Applied));
    assert_eq!(audit.len(), 3);
    assert_eq!(f.job().state, LearningJobState::Finished);
}

#[test]
fn a_stale_operation_is_skipped_alone_and_the_job_still_publishes_the_others() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    seed(&f, "s2", LessonScope::Project, "project", false);
    seed(&f, "s3", LessonScope::Project, "project", false);
    staged(
        &f,
        vec![
            operation(LessonOperationKind::Retire, vec![source(&f, "s1")], None),
            operation(
                LessonOperationKind::Replace,
                vec![source(&f, "s2")],
                Some(replacement(2, LessonScope::Project)),
            ),
            operation(LessonOperationKind::Retire, vec![source(&f, "s3")], None),
        ],
    );
    reviewed(&f, vec![decision(MemoryStatus::Promoted); 3]);
    // While the reviewer worked, s1 became a favorite and s3 changed and changed back.
    let writer = f.storage.handle();
    writer.set_lesson_favorite("s1", true).unwrap();
    writer.set_lesson_favorite("s3", true).unwrap();
    writer.set_lesson_favorite("s3", false).unwrap();
    let s1_before = f.db().memory_history("s1").unwrap();

    assert!(publish(&f));

    assert_eq!(
        f.job().state,
        LearningJobState::Finished,
        "stale is not a failure"
    );
    assert_eq!(status_of(&f, "s1"), MemoryStatus::Promoted);
    assert_eq!(f.db().memory_history("s1").unwrap(), s1_before);
    assert_eq!(status_of(&f, "s3"), MemoryStatus::Promoted);
    assert_eq!(status_of(&f, "s2"), MemoryStatus::Retired);
    assert_eq!(status_of(&f, "project:job:op2"), MemoryStatus::Promoted);
    let audit = f
        .db()
        .learning_publication_operations("job")
        .unwrap()
        .unwrap();
    assert!(matches!(audit[0].outcome, OperationOutcome::Stale { .. }));
    assert_eq!(audit[1].outcome, OperationOutcome::Applied);
    assert!(matches!(audit[2].outcome, OperationOutcome::Stale { .. }));
}

#[test]
fn a_merge_with_one_changed_source_applies_none_of_its_parts() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    seed(&f, "s2", LessonScope::Project, "project", false);
    staged(
        &f,
        vec![operation(
            LessonOperationKind::Merge,
            vec![source(&f, "s1"), source(&f, "s2")],
            Some(replacement(1, LessonScope::Project)),
        )],
    );
    reviewed(&f, vec![decision(MemoryStatus::Promoted)]);
    f.storage.handle().set_lesson_favorite("s2", true).unwrap();
    assert!(publish(&f));
    assert_eq!(status_of(&f, "s1"), MemoryStatus::Promoted);
    assert_eq!(status_of(&f, "s2"), MemoryStatus::Promoted);
    assert!(f.db().memory_entry("project:job:op1").unwrap().is_none());
}

#[test]
fn reject_and_request_update_change_no_lesson() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    seed(&f, "s2", LessonScope::Project, "project", false);
    staged(
        &f,
        vec![
            operation(LessonOperationKind::Retire, vec![source(&f, "s1")], None),
            operation(
                LessonOperationKind::Replace,
                vec![source(&f, "s2")],
                Some(replacement(2, LessonScope::Project)),
            ),
        ],
    );
    reviewed(
        &f,
        vec![
            decision(MemoryStatus::Rejected),
            decision(MemoryStatus::Candidate),
        ],
    );
    assert!(publish(&f));
    assert_eq!(status_of(&f, "s1"), MemoryStatus::Promoted);
    assert_eq!(status_of(&f, "s2"), MemoryStatus::Promoted);
    assert!(f.db().memory_entry("project:job:op2").unwrap().is_none());
    let audit = f
        .db()
        .learning_publication_operations("job")
        .unwrap()
        .unwrap();
    assert!(
        audit
            .iter()
            .all(|a| a.outcome == OperationOutcome::NotApproved)
    );
}

#[test]
fn a_failed_job_never_publishes_an_operation_or_a_replacement_body() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    f.admit();
    f.start();
    f.change(C::ExtractionReady(f.lessons(1)));
    f.change(C::StageOperations(vec![operation(
        LessonOperationKind::Replace,
        vec![source(&f, "s1")],
        Some(replacement(1, LessonScope::Project)),
    )]));
    f.change(C::Fail(LearningEndReason::PipelineFailed));
    assert_eq!(status_of(&f, "s1"), MemoryStatus::Promoted);
    assert!(f.db().memory_entry("project:job:op1").unwrap().is_none());
    // The extraction's own lesson still follows the existing candidate-only cleanup.
    assert_eq!(status_of(&f, "project:job:1"), MemoryStatus::Candidate);
    assert!(
        f.db()
            .learning_publication_operations("job")
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_second_publish_does_not_apply_an_operation_twice() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    staged(
        &f,
        vec![operation(
            LessonOperationKind::Replace,
            vec![source(&f, "s1")],
            Some(replacement(1, LessonScope::Project)),
        )],
    );
    reviewed(&f, vec![decision(MemoryStatus::Promoted)]);
    assert!(publish(&f));
    let revision = f.db().memory_revision("project:job:op1").unwrap();
    let writer = f.storage.handle();
    let stale_key = LearningAttemptKey {
        revision: f.job().revision - 1,
        ..f.job().key()
    };
    assert!(
        !writer
            .write_learning_attempt(
                LearningAttemptWrite {
                    key: stale_key,
                    change: C::Publish
                },
                day(2)
            )
            .unwrap()
    );
    assert!(!publish(&f));
    assert_eq!(f.db().memory_revision("project:job:op1").unwrap(), revision);
}

#[test]
fn malformed_operations_are_not_staged() {
    let f = Fixture::new();
    for id in ["s1", "s2"] {
        seed(&f, id, LessonScope::Project, "project", false);
    }
    f.admit();
    f.start();
    f.change(C::ExtractionReady(Vec::new()));
    let key = f.job().key();
    let writer = f.storage.handle();
    let stage = |operations: Vec<LessonOperation>| {
        writer
            .write_learning_attempt(
                LearningAttemptWrite {
                    key: key.clone(),
                    change: C::StageOperations(operations),
                },
                day(2),
            )
            .unwrap()
    };
    let new = |slot| Some(replacement(slot, LessonScope::Project));
    let (s1, s2) = (source(&f, "s1"), source(&f, "s2"));
    use LessonOperationKind as K;
    assert!(
        !stage(vec![operation(K::Retire, vec![s1.clone()], new(1))],),
        "retire carries no body"
    );
    assert!(
        !stage(vec![operation(K::Replace, vec![s1.clone()], None)]),
        "replace needs a body"
    );
    assert!(
        !stage(vec![operation(K::Merge, vec![s1.clone()], new(1))]),
        "merge needs two sources"
    );
    assert!(
        !stage(vec![operation(
            K::Merge,
            vec![s1.clone(), s1.clone()],
            new(1)
        )]),
        "a source twice"
    );
    assert!(
        !stage(vec![
            operation(K::Retire, vec![s1.clone()], None),
            operation(K::Replace, vec![s1.clone()], new(2)),
        ]),
        "one source consumed by two operations"
    );
    assert!(
        !stage(vec![operation(K::Replace, vec![s2.clone()], new(5))]),
        "identity is the slot's"
    );
    assert!(
        !stage(vec![operation(
            K::Replace,
            vec![s2.clone()],
            Some(replacement(1, LessonScope::Harness))
        )]),
        "no harness body"
    );
    let mut blank = operation(K::Retire, vec![s2.clone()], None);
    blank.reason = "  ".into();
    assert!(!stage(vec![blank]), "a reason is required");
    assert!(stage(vec![operation(K::Retire, vec![s2], None)]));
}

#[test]
fn user_lessons_reach_across_projects_but_project_lessons_do_not() {
    let f = Fixture::new();
    seed(&f, "user-a", LessonScope::User, "other", false);
    seed(&f, "proj-a", LessonScope::Project, "other", false);
    staged(
        &f,
        vec![
            operation(
                LessonOperationKind::Retire,
                vec![source(&f, "user-a")],
                None,
            ),
            operation(
                LessonOperationKind::Retire,
                vec![source(&f, "proj-a")],
                None,
            ),
        ],
    );
    reviewed(&f, vec![decision(MemoryStatus::Promoted); 2]);
    assert!(publish(&f));
    assert_eq!(status_of(&f, "user-a"), MemoryStatus::Retired);
    assert_eq!(status_of(&f, "proj-a"), MemoryStatus::Promoted);
}

#[test]
fn a_retired_lesson_is_settled_for_every_management_action() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    staged(
        &f,
        vec![operation(
            LessonOperationKind::Retire,
            vec![source(&f, "s1")],
            None,
        )],
    );
    reviewed(&f, vec![decision(MemoryStatus::Promoted)]);
    assert!(publish(&f));
    assert!(
        f.db()
            .search_memory("project", "", Some(MemoryStatus::Promoted))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        f.db()
            .search_memory("project", "", Some(MemoryStatus::Retired))
            .unwrap()
            .len(),
        1,
        "history stays listable"
    );
    let revision = f.db().memory_revision("s1").unwrap();
    for op in MemoryOp::ALL {
        assert_eq!(
            f.storage
                .handle()
                .update_memory("s1", revision, op)
                .unwrap(),
            CasOutcome::Refused(CasRefusal::Denied(Denial::AlreadyResolved)),
            "{op:?}"
        );
    }
    assert!(f.storage.handle().set_lesson_favorite("s1", true).is_err());
}

fn secret() -> String {
    format!("sk-{}", "a".repeat(32))
}

fn publication_json(f: &Fixture) -> String {
    f.db()
        .conn
        .query_row(
            "SELECT COALESCE(reviews_json,'') || COALESCE(operations_json,'') \
             FROM learning_job_publications WHERE task_id='job'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn a_secret_in_any_text_an_operation_would_store_fails_the_publication_whatever_the_verdict() {
    // (verdict, secret placed in the reviewer's rationale, the reason, or the replacement body)
    for (status, place) in [
        (MemoryStatus::Rejected, "rationale"),
        (MemoryStatus::Candidate, "rationale"),
        (MemoryStatus::Promoted, "rationale"),
        (MemoryStatus::Rejected, "reason"),
        (MemoryStatus::Rejected, "body"),
        (MemoryStatus::Candidate, "evidence"),
    ] {
        let f = Fixture::new();
        seed(&f, "s1", LessonScope::Project, "project", false);
        let mut op = operation(
            LessonOperationKind::Replace,
            vec![source(&f, "s1")],
            Some(replacement(1, LessonScope::Project)),
        );
        let mut verdict = decision(status);
        match place {
            "rationale" => verdict.rationale = secret(),
            "reason" => op.reason = secret(),
            "body" => op.replacement.as_mut().unwrap().content = secret(),
            _ => op.replacement.as_mut().unwrap().evidence = secret(),
        }
        staged(&f, vec![op]);
        reviewed(&f, vec![verdict]);
        let before = f.job();
        let key = f.job().key();
        assert!(
            f.storage
                .handle()
                .write_learning_attempt(
                    LearningAttemptWrite {
                        key,
                        change: C::Publish
                    },
                    day(2)
                )
                .is_err(),
            "{status:?} {place}"
        );
        assert_eq!(f.job(), before, "{status:?} {place}: nothing was committed");
        assert_eq!(status_of(&f, "s1"), MemoryStatus::Promoted);
        // The job fails cleanly; no secret reaches a publication row.
        f.change(C::Fail(LearningEndReason::PipelineFailed));
        assert!(
            !publication_json(&f).contains("sk-aaaa"),
            "{status:?} {place}"
        );
        assert!(
            f.db()
                .learning_publication_operations("job")
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn a_rejected_or_stale_operation_keeps_its_reason_but_not_the_body_it_proposed() {
    let f = Fixture::new();
    seed(&f, "s1", LessonScope::Project, "project", false);
    seed(&f, "s2", LessonScope::Project, "project", false);
    seed(&f, "s3", LessonScope::Project, "project", false);
    staged(
        &f,
        vec![
            operation(
                LessonOperationKind::Replace,
                vec![source(&f, "s1")],
                Some(replacement(1, LessonScope::Project)),
            ),
            operation(
                LessonOperationKind::Replace,
                vec![source(&f, "s2")],
                Some(replacement(2, LessonScope::Project)),
            ),
            operation(
                LessonOperationKind::Replace,
                vec![source(&f, "s3")],
                Some(replacement(3, LessonScope::Project)),
            ),
        ],
    );
    reviewed(
        &f,
        vec![
            decision(MemoryStatus::Rejected),
            decision(MemoryStatus::Promoted),
            decision(MemoryStatus::Promoted),
        ],
    );
    f.storage.handle().set_lesson_favorite("s2", true).unwrap();
    assert!(publish(&f));
    let audit = f
        .db()
        .learning_publication_operations("job")
        .unwrap()
        .unwrap();
    assert_eq!(audit[0].outcome, OperationOutcome::NotApproved);
    assert!(matches!(audit[1].outcome, OperationOutcome::Stale { .. }));
    assert_eq!(audit[2].outcome, OperationOutcome::Applied);
    assert!(audit[0].operation.replacement.is_none());
    assert!(audit[1].operation.replacement.is_none());
    assert!(audit[2].operation.replacement.is_some());
    assert!(!audit[0].operation.reason.is_empty());
    let stored = publication_json(&f);
    assert!(!stored.contains("current guidance 1"), "{stored}");
    assert!(!stored.contains("current guidance 2"), "{stored}");
    assert!(
        stored.contains("current guidance 3"),
        "the applied body is the lesson itself"
    );
}
