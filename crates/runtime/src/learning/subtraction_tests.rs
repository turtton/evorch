//! Retire, replace and merge candidates: who may submit them, what they must cite, and what
//! a reviewer must state before one is approved.
use super::operations::{LessonChange, SnapshotLesson, SubtractionScope, history_line};
use super::tests::{Fixture, extract_config, inspect};
use super::*;
use crate::{AgentRunPhase, Role};

fn lesson(id: &str, scope: LessonScope, favorite: bool) -> SnapshotLesson {
    SnapshotLesson {
        id: id.into(),
        revision: 3,
        scope,
        favorite,
        content: format!("guidance of {id}"),
        handle: String::new(),
    }
}

fn scope(manual: bool, lessons: Vec<SnapshotLesson>) -> SubtractionScope {
    SubtractionScope {
        manual,
        lessons,
        omitted_lessons: 0,
    }
}

fn reference(id: &str) -> String {
    format!("lesson:{id}@3")
}

/// A boundary-like snapshot: real conversation evidence from the fixture plus `lessons`.
fn boundary_snapshot(fixture: &Fixture, lessons: Option<SubtractionScope>) -> Arc<SourceSnapshot> {
    let frozen = fixture.runtime.freeze_run_learning(RunId::new(1)).unwrap();
    let mut snapshot = SourceSnapshot::from_json(&frozen.to_json().unwrap()).unwrap();
    snapshot.subtraction = lessons;
    Arc::new(snapshot)
}

fn seed(fixture: &Fixture, extraction: RunId, snapshot: Arc<SourceSnapshot>) {
    fixture
        .runtime
        .seed_learning_snapshot(extraction, RunId::new(1), snapshot);
}

fn change(
    operation: LessonChange,
    sources: &[&str],
    content: &str,
    scope: Option<LessonScope>,
    refs: Vec<String>,
) -> StackCandidateArgs {
    StackCandidateArgs {
        operation,
        content: content.into(),
        evidence_refs: refs,
        scope,
        source_ids: sources.iter().map(|id| (*id).into()).collect(),
        reason: "the lessons say the same thing".into(),
        ..Default::default()
    }
}

fn list_lessons(fixture: &Fixture, caller: RunId, config: &RunConfig) {
    let mut offset = 0;
    loop {
        let page = fixture
            .runtime
            .inspect_lesson_snapshot(caller, config, InspectLessonsArgs { offset, limit: 4 })
            .unwrap();
        match page["next_offset"].as_u64() {
            Some(next) => offset = usize::try_from(next).unwrap(),
            None => return,
        }
    }
}

fn refs_with(ids: &[&str]) -> Vec<String> {
    let mut refs = vec!["run-2@1:m1:b0".to_owned()];
    refs.extend(ids.iter().map(|id| reference(id)));
    refs
}

#[tokio::test]
async fn done_and_goal_jobs_cannot_submit_retire_replace_or_merge() {
    let fixture = Fixture::new();
    let (caller, config) = (RunId::new(60), extract_config());
    seed(&fixture, caller, boundary_snapshot(&fixture, None));
    fixture
        .runtime
        .inspect_learning_source(caller, &config, inspect(Some("run-2")))
        .unwrap();
    assert!(
        fixture
            .runtime
            .inspect_lesson_snapshot(
                caller,
                &config,
                InspectLessonsArgs {
                    offset: 0,
                    limit: 2
                }
            )
            .is_err(),
        "a job without a lesson snapshot has nothing to read"
    );
    for (operation, sources, content) in [
        (LessonChange::Retire, vec!["a"], ""),
        (LessonChange::Replace, vec!["a"], "current"),
        (LessonChange::Merge, vec!["a", "b"], "current"),
    ] {
        let error = fixture
            .runtime
            .stack_lesson_candidate(
                caller,
                &config,
                change(
                    operation,
                    &sources,
                    content,
                    Some(LessonScope::Project),
                    refs_with(&[]),
                ),
            )
            .unwrap_err();
        assert!(
            error.contains("only a boundary or manual learning job"),
            "{operation:?}: {error}"
        );
    }
    // The same cited evidence still adds a lesson.
    fixture
        .runtime
        .stack_lesson_candidate(
            caller,
            &config,
            StackCandidateArgs {
                content: "Verify child outcomes".into(),
                evidence_refs: refs_with(&[]),
                scope: Some(LessonScope::Project),
                ..Default::default()
            },
        )
        .unwrap();
}

#[tokio::test]
async fn done_and_goal_jobs_cannot_submit_file_edits_or_advisories() {
    use super::files::ParagraphEdit;
    let fixture = Fixture::new();
    let (caller, config) = (RunId::new(61), extract_config());
    // A Done or goal job freezes conversation evidence only: no lessons and no files.
    seed(&fixture, caller, boundary_snapshot(&fixture, None));
    fixture
        .runtime
        .inspect_learning_source(caller, &config, inspect(Some("run-2")))
        .unwrap();
    for (operation, edits) in [
        (
            LessonChange::FileEdit,
            vec![ParagraphEdit {
                start: 0,
                end: 1,
                text: String::new(),
            }],
        ),
        (LessonChange::Advisory, Vec::new()),
    ] {
        let error = fixture
            .runtime
            .stack_lesson_candidate(
                caller,
                &config,
                StackCandidateArgs {
                    operation,
                    evidence_refs: refs_with(&[]),
                    target: Some("f0".into()),
                    edits,
                    reason: "the paragraph repeats another".into(),
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(
            error.contains("only a boundary or manual learning job can change instruction files"),
            "{operation:?}: {error}"
        );
    }
    // Nothing was staged: the same job still adds a lesson.
    fixture
        .runtime
        .stack_lesson_candidate(
            caller,
            &config,
            StackCandidateArgs {
                content: "Verify child outcomes".into(),
                evidence_refs: refs_with(&[]),
                scope: Some(LessonScope::Project),
                ..Default::default()
            },
        )
        .unwrap();
}
#[tokio::test]
async fn a_change_must_cite_the_exact_unfavored_unconsumed_lessons_it_consumes() {
    let fixture = Fixture::new();
    let (caller, config) = (RunId::new(61), extract_config());
    let lessons = vec![
        lesson("a", LessonScope::Project, false),
        lesson("b", LessonScope::Project, false),
        lesson("c", LessonScope::Project, false),
        lesson("fav", LessonScope::Project, true),
        lesson("u", LessonScope::User, false),
    ];
    seed(
        &fixture,
        caller,
        boundary_snapshot(&fixture, Some(scope(false, lessons))),
    );
    fixture
        .runtime
        .inspect_learning_source(caller, &config, inspect(Some("run-2")))
        .unwrap();
    list_lessons(&fixture, caller, &config);
    let stack = |args| {
        fixture
            .runtime
            .stack_lesson_candidate(caller, &config, args)
    };
    let project = Some(LessonScope::Project);

    assert!(
        stack(change(
            LessonChange::Retire,
            &["fav"],
            "",
            project,
            refs_with(&["fav"])
        ))
        .unwrap_err()
        .contains("favorite")
    );
    assert!(
        stack(change(
            LessonChange::Retire,
            &["a"],
            "",
            project,
            refs_with(&[])
        ))
        .unwrap_err()
        .contains("lesson:a@3"),
        "a conversation reference does not stand in for the lesson read"
    );
    assert!(
        stack(change(
            LessonChange::Retire,
            &["a"],
            "a body",
            project,
            refs_with(&["a"])
        ))
        .unwrap_err()
        .contains("no body")
    );
    assert!(
        stack(change(
            LessonChange::Replace,
            &["u"],
            "now",
            project,
            refs_with(&["u"])
        ))
        .unwrap_err()
        .contains("scope")
    );
    assert!(
        stack(change(
            LessonChange::Merge,
            &["a"],
            "now",
            project,
            refs_with(&["a"])
        ))
        .unwrap_err()
        .contains("source lessons")
    );
    assert!(
        stack(change(
            LessonChange::Retire,
            &["nope"],
            "",
            project,
            refs_with(&[])
        ))
        .unwrap_err()
        .contains("not in this job's lesson snapshot")
    );
    let mut blank_reason = change(LessonChange::Retire, &["a"], "", project, refs_with(&["a"]));
    blank_reason.reason = " ".into();
    assert!(stack(blank_reason).is_err());

    stack(change(
        LessonChange::Retire,
        &["a"],
        "",
        project,
        refs_with(&["a"]),
    ))
    .unwrap();
    assert!(
        stack(change(
            LessonChange::Replace,
            &["a"],
            "now",
            project,
            refs_with(&["a"])
        ))
        .unwrap_err()
        .contains("already consumed")
    );
    stack(change(
        LessonChange::Merge,
        &["b", "c"],
        "Keep both conditions of b and c",
        project,
        refs_with(&["b", "c"]),
    ))
    .unwrap();
}

#[tokio::test]
async fn a_user_scope_change_is_approved_only_with_a_cross_project_basis() {
    let fixture = Fixture::new();
    let config = extract_config();
    let extraction =
        fixture
            .runtime
            .delegate_background(Role::Worker, "extract".into(), config.clone());
    assert_eq!(
        fixture.runtime.wait(extraction).await.unwrap(),
        AgentRunPhase::Done
    );
    let lessons = vec![
        lesson("u", LessonScope::User, false),
        lesson("p", LessonScope::Project, false),
    ];
    seed(
        &fixture,
        extraction,
        boundary_snapshot(&fixture, Some(scope(false, lessons))),
    );
    fixture
        .runtime
        .inspect_learning_source(extraction, &config, inspect(Some("run-2")))
        .unwrap();
    list_lessons(&fixture, extraction, &config);
    for (id, lesson_scope) in [("u", LessonScope::User), ("p", LessonScope::Project)] {
        fixture
            .runtime
            .stack_lesson_candidate(
                extraction,
                &config,
                change(
                    LessonChange::Retire,
                    &[id],
                    "",
                    Some(lesson_scope),
                    refs_with(&[id]),
                ),
            )
            .unwrap();
    }
    let candidates = fixture.runtime.learning_candidates(extraction).unwrap();
    assert_eq!(candidates.len(), 2);

    let review_config = RunConfig {
        purpose: RunPurpose::LessonReview {
            source_run_id: RunId::new(1),
            extraction_run_id: extraction,
        },
        learning_internal: true,
        ..Default::default()
    };
    let reviewer =
        fixture
            .runtime
            .delegate_background(Role::Reviewer, "review".into(), review_config.clone());
    assert_eq!(
        fixture.runtime.wait(reviewer).await.unwrap(),
        AgentRunPhase::Done
    );
    fixture
        .runtime
        .list_lesson_candidates(
            reviewer,
            &review_config,
            ListCandidatesArgs {
                offset: 0,
                limit: 2,
            },
        )
        .unwrap();
    fixture
        .runtime
        .inspect_learning_source(reviewer, &review_config, inspect(Some("run-2")))
        .unwrap();
    list_lessons(&fixture, reviewer, &review_config);
    let approve = |candidate: &LessonCandidate, basis: Option<&str>| LessonReview {
        candidate_id: candidate.id.clone(),
        verdict: LessonVerdict::Approve,
        rationale: "both lessons read; nothing the source requires is lost".into(),
        evidence_refs: candidate.evidence_refs.clone(),
        cross_project_basis: basis.map(str::to_owned),
    };
    let user = candidates
        .iter()
        .find(|c| c.scope == LessonScope::User)
        .unwrap();
    let project = candidates
        .iter()
        .find(|c| c.scope == LessonScope::Project)
        .unwrap();

    let error = fixture
        .runtime
        .submit_lesson_review(reviewer, &review_config, approve(user, None))
        .unwrap_err();
    assert!(error.contains("cross_project_basis"), "{error}");
    assert!(
        fixture
            .runtime
            .submit_lesson_review(reviewer, &review_config, approve(user, Some("  ")))
            .is_err()
    );
    let reject = LessonReview {
        verdict: LessonVerdict::Reject,
        evidence_refs: Vec::new(),
        ..approve(user, None)
    };
    fixture
        .runtime
        .submit_lesson_review(reviewer, &review_config, reject)
        .expect("a single-project change is rejected without a basis");
    fixture
        .runtime
        .submit_lesson_review(reviewer, &review_config, approve(project, None))
        .expect("a project-scope change needs no cross-project basis");

    // A second job's reviewer that states the basis may approve the user-scope change.
    let basis = Some("The preference is about review etiquette, not about this codebase");
    let fixture2 = Fixture::new();
    let extraction2 =
        fixture2
            .runtime
            .delegate_background(Role::Worker, "extract".into(), config.clone());
    assert_eq!(
        fixture2.runtime.wait(extraction2).await.unwrap(),
        AgentRunPhase::Done
    );
    seed(
        &fixture2,
        extraction2,
        boundary_snapshot(
            &fixture2,
            Some(scope(false, vec![lesson("u", LessonScope::User, false)])),
        ),
    );
    fixture2
        .runtime
        .inspect_learning_source(extraction2, &config, inspect(Some("run-2")))
        .unwrap();
    list_lessons(&fixture2, extraction2, &config);
    fixture2
        .runtime
        .stack_lesson_candidate(
            extraction2,
            &config,
            change(
                LessonChange::Retire,
                &["u"],
                "",
                Some(LessonScope::User),
                refs_with(&["u"]),
            ),
        )
        .unwrap();
    let candidate = fixture2
        .runtime
        .learning_candidates(extraction2)
        .unwrap()
        .remove(0);
    let review_config2 = RunConfig {
        purpose: RunPurpose::LessonReview {
            source_run_id: RunId::new(1),
            extraction_run_id: extraction2,
        },
        ..review_config
    };
    let reviewer2 = fixture2.runtime.delegate_background(
        Role::Reviewer,
        "review".into(),
        review_config2.clone(),
    );
    assert_eq!(
        fixture2.runtime.wait(reviewer2).await.unwrap(),
        AgentRunPhase::Done
    );
    fixture2
        .runtime
        .list_lesson_candidates(
            reviewer2,
            &review_config2,
            ListCandidatesArgs {
                offset: 0,
                limit: 1,
            },
        )
        .unwrap();
    fixture2
        .runtime
        .inspect_learning_source(reviewer2, &review_config2, inspect(Some("run-2")))
        .unwrap();
    list_lessons(&fixture2, reviewer2, &review_config2);
    fixture2
        .runtime
        .submit_lesson_review(reviewer2, &review_config2, approve(&candidate, basis))
        .unwrap();
}

#[tokio::test]
async fn a_manual_review_has_no_conversation_to_cite_or_to_learn_from() {
    let fixture = Fixture::new();
    let (caller, config) = (RunId::new(62), extract_config());
    let mut snapshot = SourceSnapshot::empty();
    snapshot.subtraction = Some(scope(
        true,
        vec![
            lesson("a", LessonScope::Project, false),
            lesson("b", LessonScope::Project, false),
        ],
    ));
    seed(&fixture, caller, Arc::new(snapshot));
    list_lessons(&fixture, caller, &config);
    let stack = |args| {
        fixture
            .runtime
            .stack_lesson_candidate(caller, &config, args)
    };
    let project = Some(LessonScope::Project);

    assert!(
        stack(change(
            LessonChange::Retire,
            &["a"],
            "",
            project,
            refs_with(&["a"])
        ))
        .is_err(),
        "a manual snapshot has no conversation record to have read"
    );
    let manual = scope(true, vec![lesson("a", LessonScope::Project, false)]);
    let error = super::operations::validate_candidate(
        Some(&manual),
        None,
        &[],
        &change(LessonChange::Retire, &["a"], "", project, refs_with(&["a"])),
    )
    .err()
    .unwrap();
    assert!(error.contains("no conversation to cite"), "{error}");
    assert!(
        stack(StackCandidateArgs {
            content: "A new lesson".into(),
            evidence_refs: vec![reference("a")],
            scope: project,
            ..Default::default()
        })
        .unwrap_err()
        .contains("cannot add")
    );
    stack(change(
        LessonChange::Merge,
        &["a", "b"],
        "Keep the conditions of both",
        project,
        vec![reference("a"), reference("b")],
    ))
    .unwrap();
}

#[test]
fn history_wording_is_judged_by_the_shape_of_a_line_not_by_a_word() {
    for tombstone in [
        "削除済み: 旧デプロイ手順",
        "- 廃止済み：古い承認フロー",
        "旧手順は削除済み。",
        "> Removed: the old check",
        "The retry step was removed.",
        "ステップ3を削除しました。",
        "Keep this.\n旧ルール: 手動承認",
    ] {
        assert!(history_line(tombstone).is_some(), "{tombstone}");
    }
    for current in [
        "ログイン不要で閲覧できる",
        "Deleted rows are kept for 30 days",
        "Do not delete the lock file; removal breaks the build",
        "不要なファイルは作らない",
        "古い手順書は参照しない",
    ] {
        assert_eq!(history_line(current), None, "{current}");
    }
    assert_eq!(
        history_line("current\n削除済み: x").map(|(line, _)| line),
        Some(2)
    );
}

#[test]
fn a_replacement_body_is_checked_but_the_reason_is_free_to_explain() {
    let lessons = || scope(false, vec![lesson("a", LessonScope::Project, false)]);
    let args = |content: &str, reason: &str| StackCandidateArgs {
        reason: reason.into(),
        ..change(
            LessonChange::Replace,
            &["a"],
            content,
            Some(LessonScope::Project),
            vec![reference("a")],
        )
    };
    let check = |args| super::operations::validate_candidate(Some(&lessons()), None, &[], &args);
    assert!(check(args("削除済み: 旧手順", "古い手順の墓標")).is_err());
    assert!(
        check(args(
            "ログイン不要で閲覧できる",
            "旧手順は削除済み。新手順に置き換える"
        ))
        .is_ok()
    );
    assert!(
        check(args(
            "Use the current runbook",
            "removed: the old runbook is obsolete"
        ))
        .is_ok()
    );
}

#[test]
fn additions_come_first_and_each_change_names_its_own_replacement() {
    let candidate = |id: &str, change: LessonChange, sources: &[&str]| LessonCandidate {
        id: id.into(),
        content: if change == LessonChange::Retire {
            String::new()
        } else {
            format!("body {id}")
        },
        evidence_refs: vec!["run-1@1:m1:b0".into()],
        scope: LessonScope::Project,
        change,
        sources: sources
            .iter()
            .map(|id| storage::learning_jobs::LessonSourceRef {
                id: (*id).into(),
                revision: 3,
            })
            .collect(),
        reason: "why".into(),
        file: None,
    };
    let candidates = vec![
        candidate("c1", LessonChange::Retire, &["a"]),
        candidate("c2", LessonChange::Add, &[]),
        candidate("c3", LessonChange::Merge, &["b", "c"]),
    ];
    let (adds, changes) = ordered(&candidates);
    assert_eq!(
        adds.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c2"]
    );
    assert_eq!(
        changes.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["c1", "c3"]
    );
    let retire = operation("proj", "task", changes[0], 1, &changes[0].evidence_refs).unwrap();
    assert_eq!(
        retire.kind,
        storage::learning_jobs::LessonOperationKind::Retire
    );
    assert!(retire.replacement.is_none());
    let merge = operation("proj", "task", changes[1], 2, &changes[1].evidence_refs).unwrap();
    assert_eq!(merge.replacement.as_ref().unwrap().id, "proj:task:op2");
    assert_eq!(merge.sources.len(), 2);
    assert!(operation("proj", "task", adds[0], 1, &adds[0].evidence_refs).is_none());
}

// Given: a snapshot whose lessons have handles unlike their ids
// When: references are resolved for storage
// Then: a snapshot reference becomes `lesson:<id>@<revision>`, a conversation reference passes
//       unchanged, and a `lesson:` reference the snapshot does not hold is refused
#[test]
fn a_stored_reference_names_the_lesson_by_id_and_a_stray_handle_is_refused() {
    let lessons = scope(
        false,
        vec![
            SnapshotLesson {
                handle: "n0".into(),
                ..lesson("project:long-id", LessonScope::Project, false)
            },
            SnapshotLesson {
                handle: "n1".into(),
                ..lesson("project:other", LessonScope::Project, false)
            },
        ],
    );
    let refs = |list: &[&str]| list.iter().map(|r| (*r).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        stored_refs(
            Some(&lessons),
            None,
            &refs(&["run-1@6:m4:b0", "lesson:n1@3", "lesson:n0@3"])
        )
        .unwrap(),
        [
            "run-1@6:m4:b0",
            "lesson:project:other@3",
            "lesson:project:long-id@3"
        ]
    );
    assert!(stored_refs(Some(&lessons), None, &refs(&["lesson:n2@3"])).is_err());
    assert!(stored_refs(Some(&lessons), None, &refs(&["lesson:n0@9"])).is_err());
    assert!(stored_refs(Some(&lessons), None, &refs(&["lesson:project:long-id@3"])).is_err());
    let args = change(
        LessonChange::Add,
        &[],
        "A new rule",
        Some(LessonScope::Project),
        refs(&["lesson:n5@3"]),
    );
    assert!(super::operations::validate_candidate(Some(&lessons), None, &[], &args).is_err());
}

// Given: promoted lessons whose ids have the length a Boundary job's published lessons really
//        have (longer than the 128 bytes one evidence reference may take)
// When: the next job reads them from the captured snapshot and merges them
// Then: the references it reads fit the limit and the merge is accepted with the real ids
#[tokio::test]
async fn lessons_with_production_length_ids_are_cited_by_a_short_reference() {
    let fixture = Fixture::new();
    let ids: Vec<String> = (0..2)
        .map(|slot| {
            format!(
                "project:boundary-learning:run-01m8z2j480q5nr5xsh23yk71eq:{}:op{slot}",
                "0123456789abcdef".repeat(4)
            )
        })
        .collect();
    for id in &ids {
        assert!(format!("lesson:{id}@3").len() > 128, "the id must be long");
        let lesson = storage::memory::Lesson {
            id: id.clone(),
            project: "project".into(),
            task_id: "seed".into(),
            content: format!("guidance of {id}"),
            evidence: "[\"seed#1\"]".into(),
            scope: LessonScope::Project,
        };
        let writer = fixture.storage.handle();
        writer.append_lesson(&lesson).unwrap();
        writer.validate_lesson(id, &lesson.evidence).unwrap();
        writer.promote_lesson(id).unwrap();
    }
    let captured = fixture
        .runtime
        .capture_subtraction_scope("project", false)
        .expect("promoted lessons give a snapshot");
    let (caller, config) = (RunId::new(62), extract_config());
    seed(
        &fixture,
        caller,
        boundary_snapshot(&fixture, Some(captured)),
    );
    fixture
        .runtime
        .inspect_learning_source(caller, &config, inspect(Some("run-2")))
        .unwrap();
    let page = fixture
        .runtime
        .inspect_lesson_snapshot(
            caller,
            &config,
            InspectLessonsArgs {
                offset: 0,
                limit: 4,
            },
        )
        .unwrap();
    let mut refs = vec!["run-2@1:m1:b0".to_owned()];
    refs.extend(
        page["lessons"]
            .as_array()
            .unwrap()
            .iter()
            .map(|lesson| lesson["reference"].as_str().unwrap().to_owned()),
    );
    assert_eq!(refs.len(), 3);
    assert!(refs.iter().all(|reference| reference.len() <= 128));

    let source_ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    fixture
        .runtime
        .stack_lesson_candidate(
            caller,
            &config,
            change(
                LessonChange::Merge,
                &source_ids,
                "Keep both conditions",
                Some(LessonScope::Project),
                refs,
            ),
        )
        .expect("the merge cites the short references and names the real ids");
}
