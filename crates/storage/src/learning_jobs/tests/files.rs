//! Reviewed proposals about instruction files: they become visible only when the reviewer
//! approved them, they never touch a file, and a person's decision moves them one step at a time.
use super::attempts::Fixture;
use super::*;
use crate::file_proposals::{
    ApplyResult, FileEditRange, FileKind, FileProposalDraft, FileProposalKind, FileProposalState,
    FileScope, FileTarget, Refusal, Write, Written, content_hash,
};
use crate::learning_jobs::LearningAttemptChange as C;
use crate::memory::MemoryStatus;

const BASE: &str =
    "# Rules\n\nAlways run the formatter.\n\nRun the formatter before every commit.\n";

fn target() -> FileTarget {
    FileTarget {
        scope: FileScope::Project,
        kind: FileKind::AgentsMd,
        key: "AGENTS.md".into(),
        label: "AGENTS.md".into(),
        path: "/repo/AGENTS.md".into(),
    }
}

/// Deletes the second paragraph of [`BASE`].
fn deletion() -> Vec<FileEditRange> {
    let start = BASE.find("Always").unwrap();
    let end = BASE.find("Run the formatter before").unwrap();
    vec![FileEditRange {
        start,
        end,
        original: BASE[start..end].into(),
        text: String::new(),
    }]
}

fn draft(edits: Vec<FileEditRange>) -> FileProposalDraft {
    let after = crate::file_proposals::apply_edits(BASE, &edits).unwrap();
    FileProposalDraft {
        target: target(),
        base_hash: content_hash(BASE.as_bytes()),
        after_hash: Some(content_hash(after.as_bytes())),
        edits,
        evidence: vec!["lesson:x@1".into()],
    }
}

fn advisory() -> FileProposalDraft {
    FileProposalDraft {
        edits: Vec::new(),
        after_hash: None,
        ..draft(deletion())
    }
}

fn operation(kind: LessonOperationKind, file: FileProposalDraft) -> LessonOperation {
    LessonOperation {
        kind,
        sources: Vec::new(),
        replacement: None,
        reason: "the second paragraph repeats the first".into(),
        file: Some(file),
    }
}

fn edit_operation() -> LessonOperation {
    operation(LessonOperationKind::FileEdit, draft(deletion()))
}

fn decision(status: MemoryStatus) -> LearningReviewDecision {
    LearningReviewDecision {
        status,
        rationale: "paragraphs read; nothing the first lacks".into(),
    }
}

fn staged(f: &Fixture, operations: Vec<LessonOperation>) -> bool {
    f.admit();
    f.start();
    f.change(C::ExtractionReady(Vec::new()));
    let key = f.job().key();
    f.storage
        .handle()
        .write_learning_attempt(
            LearningAttemptWrite {
                key,
                change: C::StageOperations(operations),
            },
            day(2),
        )
        .unwrap()
}

fn reviewed_and_published(f: &Fixture, decisions: Vec<LearningReviewDecision>) {
    f.change(C::BindRun {
        run: "review".into(),
        review: true,
    });
    f.change(C::ReviewReady(decisions));
    f.change(C::Publish);
}

fn proposals(f: &Fixture) -> Vec<crate::file_proposals::FileProposal> {
    f.db().file_proposals("project", 50).unwrap()
}

fn write(f: &Fixture, write: Write) -> Written {
    f.storage
        .handle()
        .write_file_proposal(write, day(3))
        .unwrap()
}

fn only_proposal(f: &Fixture) -> crate::file_proposals::FileProposal {
    let mut all = proposals(f);
    assert_eq!(all.len(), 1);
    all.remove(0)
}

#[test]
fn only_an_approved_proposal_becomes_visible_and_none_touches_a_lesson() {
    for (status, visible) in [
        (MemoryStatus::Promoted, true),
        (MemoryStatus::Rejected, false),
        (MemoryStatus::Candidate, false),
    ] {
        let f = Fixture::new();
        assert!(staged(
            &f,
            vec![
                edit_operation(),
                operation(LessonOperationKind::Advisory, advisory())
            ]
        ));
        reviewed_and_published(&f, vec![decision(status); 2]);
        let all = proposals(&f);
        assert_eq!(all.len(), if visible { 2 } else { 0 }, "{status:?}");
        if visible {
            assert!(
                all.iter()
                    .all(|proposal| proposal.state == FileProposalState::Pending)
            );
            let kinds: Vec<_> = all.iter().map(|proposal| proposal.kind).collect();
            assert!(kinds.contains(&FileProposalKind::FileEdit));
            assert!(kinds.contains(&FileProposalKind::Advisory));
        }
    }
}

/// A reviewer that rejects a change because its text records what was removed (a history note
/// instead of the current guidance) leaves no trace a person could see or open, and does not
/// hold the file back from the next review.
#[test]
fn a_proposal_rejected_for_history_wording_is_in_neither_the_list_nor_the_detail() {
    let noted = || {
        let mut edits = deletion();
        edits[0].text = "Removed: the repeated formatter paragraph.\n\n".into();
        operation(LessonOperationKind::FileEdit, draft(edits))
    };
    // The same change, approved, shows which id it would have had.
    let approved = Fixture::new();
    assert!(staged(&approved, vec![noted()]));
    reviewed_and_published(&approved, vec![decision(MemoryStatus::Promoted)]);
    let id = only_proposal(&approved).id;

    let rejected = Fixture::new();
    assert!(staged(&rejected, vec![noted()]));
    reviewed_and_published(
        &rejected,
        vec![LearningReviewDecision {
            status: MemoryStatus::Rejected,
            rationale: "the text records what was removed instead of what holds now".into(),
        }],
    );
    assert!(proposals(&rejected).is_empty(), "not in the list");
    assert_eq!(
        rejected.db().file_proposal("project", &id).unwrap(),
        None,
        "not in the detail"
    );
    assert!(
        rejected
            .db()
            .file_target_holds("project")
            .unwrap()
            .is_empty(),
        "and it holds no file back from a later review"
    );
}

#[test]
fn a_failed_job_publishes_no_proposal() {
    let f = Fixture::new();
    assert!(staged(&f, vec![edit_operation()]));
    f.change(C::Fail(LearningEndReason::PipelineFailed));
    assert!(proposals(&f).is_empty());
}

#[test]
fn a_proposal_is_not_staged_unless_its_shape_holds() {
    let overlapping = {
        let mut edits = deletion();
        edits.push(FileEditRange {
            start: edits[0].start + 1,
            end: edits[0].end,
            original: BASE[edits[0].start + 1..edits[0].end].into(),
            text: "x".into(),
        });
        FileProposalDraft {
            edits,
            ..draft(deletion())
        }
    };
    let advisory_with_edits = FileProposalDraft {
        edits: deletion(),
        ..advisory()
    };
    let edit_without_edits = FileProposalDraft {
        edits: Vec::new(),
        ..draft(deletion())
    };
    let wrong_original = FileProposalDraft {
        edits: vec![FileEditRange {
            original: "not the bytes".into(),
            ..deletion().remove(0)
        }],
        ..draft(deletion())
    };
    for (kind, file) in [
        (LessonOperationKind::FileEdit, overlapping),
        (LessonOperationKind::Advisory, advisory_with_edits),
        (LessonOperationKind::FileEdit, edit_without_edits),
        (LessonOperationKind::FileEdit, wrong_original),
        (LessonOperationKind::FileEdit, advisory()),
    ] {
        let f = Fixture::new();
        assert!(!staged(&f, vec![operation(kind, file)]));
    }
}

#[test]
fn confirming_one_proposal_never_applies_another_and_a_repeat_is_idempotent() {
    let f = Fixture::new();
    let other = {
        let start = BASE.find("# Rules").unwrap();
        let end = start + "# Rules".len();
        draft(vec![FileEditRange {
            start,
            end,
            original: BASE[start..end].into(),
            text: "# Project rules".into(),
        }])
    };
    assert!(staged(
        &f,
        vec![
            edit_operation(),
            operation(LessonOperationKind::FileEdit, other)
        ]
    ));
    reviewed_and_published(&f, vec![decision(MemoryStatus::Promoted); 2]);
    let all = proposals(&f);
    assert_eq!(all.len(), 2);
    let (a, b) = (&all[0], &all[1]);

    // The digest a person saw for A cannot start B.
    assert_eq!(
        write(
            &f,
            Write::BeginApply {
                project: "project".into(),
                id: b.id.clone(),
                expected_digest: a.digest.clone(),
                operation_id: "op-1".into(),
            }
        ),
        Written::Refused(Refusal::DigestMismatch)
    );
    let begin = Write::BeginApply {
        project: "project".into(),
        id: a.id.clone(),
        expected_digest: a.digest.clone(),
        operation_id: "op-1".into(),
    };
    assert!(matches!(
        write(&f, begin.clone()),
        Written::Changed(p) if p.state == FileProposalState::Applying
    ));
    assert!(matches!(write(&f, begin), Written::AlreadyDone(_)));
    // The same file is being written: the second proposal waits.
    assert_eq!(
        write(
            &f,
            Write::BeginApply {
                project: "project".into(),
                id: b.id.clone(),
                expected_digest: b.digest.clone(),
                operation_id: "op-2".into(),
            }
        ),
        Written::Refused(Refusal::TargetBusy)
    );
    // An applying proposal is held for the automatic review, and a finished one makes the
    // sibling made from the same bytes stale.
    assert!(
        f.db()
            .file_target_holds("project")
            .unwrap()
            .iter()
            .any(|hold| hold.state == FileProposalState::Applying)
    );
    assert!(matches!(
        write(
            &f,
            Write::FinishApply {
                project: "project".into(),
                id: a.id.clone(),
                operation_id: "op-1".into(),
                result: ApplyResult::Applied,
            }
        ),
        Written::Changed(p) if p.state == FileProposalState::Applied
    ));
    let sibling = f.db().file_proposal("project", &b.id).unwrap().unwrap();
    assert_eq!(sibling.state, FileProposalState::Stale);
    // A stale proposal cannot be confirmed any more.
    assert_eq!(
        write(
            &f,
            Write::BeginApply {
                project: "project".into(),
                id: b.id.clone(),
                expected_digest: b.digest.clone(),
                operation_id: "op-3".into(),
            }
        ),
        Written::Refused(Refusal::WrongState(FileProposalState::Stale))
    );
}

#[test]
fn an_advisory_can_be_closed_but_never_applied() {
    let f = Fixture::new();
    assert!(staged(
        &f,
        vec![operation(LessonOperationKind::Advisory, advisory())]
    ));
    reviewed_and_published(&f, vec![decision(MemoryStatus::Promoted)]);
    let advisory = only_proposal(&f);
    assert_eq!(
        write(
            &f,
            Write::BeginApply {
                project: "project".into(),
                id: advisory.id.clone(),
                expected_digest: advisory.digest.clone(),
                operation_id: "forged".into(),
            }
        ),
        Written::Refused(Refusal::NotAnEdit)
    );
    assert_eq!(
        only_proposal(&f).state,
        FileProposalState::Pending,
        "a refused apply changes nothing"
    );
    let close = Write::Dismiss {
        project: "project".into(),
        id: advisory.id.clone(),
        expected_digest: advisory.digest.clone(),
    };
    assert!(matches!(
        write(&f, close.clone()),
        Written::Changed(p) if p.state == FileProposalState::Dismissed
    ));
    assert!(matches!(write(&f, close), Written::AlreadyDone(_)));
}

#[test]
fn the_files_an_automatic_review_leaves_alone_are_the_open_and_the_closed_ones() {
    let f = Fixture::new();
    assert!(staged(&f, vec![edit_operation()]));
    reviewed_and_published(&f, vec![decision(MemoryStatus::Promoted)]);
    let proposal = only_proposal(&f);
    let holds = f.db().file_target_holds("project").unwrap();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].state, FileProposalState::Pending);
    assert_eq!(holds[0].base_hash, proposal.base_hash);
    assert!(f.db().file_target_holds("another").unwrap().is_empty());

    write(
        &f,
        Write::Dismiss {
            project: "project".into(),
            id: proposal.id,
            expected_digest: proposal.digest,
        },
    );
    let holds = f.db().file_target_holds("project").unwrap();
    assert_eq!(holds[0].state, FileProposalState::Dismissed);
    assert_eq!(
        holds[0].base_hash,
        content_hash(BASE.as_bytes()),
        "a closed proposal holds the file only while its bytes are the ones it was made from"
    );
}

#[test]
fn an_identical_open_proposal_is_not_published_twice() {
    let f = Fixture::new();
    assert!(staged(&f, vec![edit_operation(), edit_operation()]));
    reviewed_and_published(&f, vec![decision(MemoryStatus::Promoted); 2]);
    assert_eq!(proposals(&f).len(), 1);
    let publication = f
        .db()
        .conn
        .query_row(
            "SELECT operations_json FROM learning_job_publications",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap();
    assert!(publication.contains("identical proposal"), "{publication}");
}

#[test]
fn a_secret_in_a_proposed_text_fails_the_publication_whatever_the_verdict() {
    let secret = format!("{}{}", "sk-", "A".repeat(40));
    let mut file = draft(deletion());
    file.edits[0].text = format!("token {secret}");
    file.after_hash = Some(content_hash(b"changed"));
    let f = Fixture::new();
    assert!(staged(
        &f,
        vec![operation(LessonOperationKind::FileEdit, file)]
    ));
    f.change(C::BindRun {
        run: "review".into(),
        review: true,
    });
    f.change(C::ReviewReady(vec![decision(MemoryStatus::Rejected)]));
    let key = f.job().key();
    let published = f
        .storage
        .handle()
        .write_learning_attempt(
            LearningAttemptWrite {
                key,
                change: C::Publish,
            },
            day(2),
        )
        .is_ok_and(|applied| applied);
    assert!(!published);
    assert!(proposals(&f).is_empty());
}
