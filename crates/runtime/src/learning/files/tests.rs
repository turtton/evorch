//! The paragraph model, the host-side validation of file edits, and which files a job is
//! offered.
use super::*;
use crate::learning::operations::LessonChange;
use crate::learning::tests::{Fixture, extract_config};
use crate::learning::{LessonScope, StackCandidateArgs};
use std::sync::Arc;

fn file(content: &str, kind: FileKind, body_start: usize) -> SnapshotFile {
    let digest = content_hash(content.as_bytes());
    SnapshotFile {
        handle: "f0".into(),
        target: FileTarget {
            scope: FileScope::Project,
            kind,
            key: "AGENTS.md".into(),
            label: "AGENTS.md".into(),
            path: "/repo/AGENTS.md".into(),
        },
        digest,
        content: content.into(),
        body_start,
    }
}

fn agents(content: &str) -> SnapshotFile {
    file(content, FileKind::AgentsMd, 0)
}

fn edit(start: usize, end: usize, text: &str) -> ParagraphEdit {
    ParagraphEdit {
        start,
        end,
        text: text.into(),
    }
}

fn after(file: &SnapshotFile, edits: &[ParagraphEdit]) -> String {
    let validated = validate_edit(file, edits, vec!["file:project/AGENTS.md@x".into()]).unwrap();
    apply_edits(&file.content, &validated.draft.edits).unwrap()
}

const DOC: &str = "# Rules\n\nRun the formatter.\n\n```sh\ncargo fmt\n\ncargo clippy\n```\n\nAsk before pushing.\n";

#[test]
fn paragraphs_are_separated_by_blank_lines_outside_code_fences() {
    let found: Vec<_> = paragraphs(DOC, 0)
        .into_iter()
        .map(|(start, end)| &DOC[start..end])
        .collect();
    assert_eq!(
        found,
        [
            "# Rules",
            "Run the formatter.",
            "```sh\ncargo fmt\n\ncargo clippy\n```",
            "Ask before pushing."
        ]
    );
    // A skill's frontmatter is not editable text: paragraphs start after it.
    let skill = "---\nname: a\ndescription: b\n---\nFirst.\n\nSecond.\n";
    let body_start = skill.len() - "First.\n\nSecond.\n".len();
    assert_eq!(
        paragraphs(skill, body_start)
            .into_iter()
            .map(|(start, end)| &skill[start..end])
            .collect::<Vec<_>>(),
        ["First.", "Second."]
    );
}

#[test]
fn paragraph_edits_become_exact_byte_ranges_that_keep_the_rest_of_the_file() {
    let doc = agents(DOC);
    // A deletion removes the paragraph and the blank line after it; adds nothing.
    assert_eq!(
        after(&doc, &[edit(1, 2, "")]),
        "# Rules\n\n```sh\ncargo fmt\n\ncargo clippy\n```\n\nAsk before pushing.\n"
    );
    // Deleting the last paragraph takes the blank line before it, so the file still ends well.
    assert_eq!(
        after(&doc, &[edit(3, 4, "")]),
        "# Rules\n\nRun the formatter.\n\n```sh\ncargo fmt\n\ncargo clippy\n```\n"
    );
    // A merge is one text over several paragraphs.
    assert_eq!(
        after(
            &doc,
            &[edit(1, 4, "Run the formatter, then ask before pushing.")]
        ),
        "# Rules\n\nRun the formatter, then ask before pushing.\n"
    );
    // An insertion goes before the paragraph, or after the last one.
    assert_eq!(
        after(&doc, &[edit(1, 1, "Read this first.")]),
        "# Rules\n\nRead this first.\n\nRun the formatter.\n\n```sh\ncargo fmt\n\ncargo clippy\n```\n\nAsk before pushing.\n"
    );
    assert_eq!(
        after(&doc, &[edit(4, 4, "Last.")]),
        format!("{}\n\nLast.\n", DOC.trim_end())
    );
    // Several edits apply together against the bytes that were read.
    assert_eq!(
        after(&doc, &[edit(0, 1, "# Project rules"), edit(3, 4, "")]),
        "# Project rules\n\nRun the formatter.\n\n```sh\ncargo fmt\n\ncargo clippy\n```\n"
    );
    // The draft quotes the original bytes of every range.
    let validated = validate_edit(&doc, &[edit(1, 2, "")], Vec::new()).unwrap();
    assert_eq!(validated.draft.edits[0].original, "Run the formatter.\n\n");
    assert_eq!(validated.draft.base_hash, doc.digest);
    assert_ne!(
        validated.draft.after_hash.as_deref(),
        Some(doc.digest.as_str())
    );
}

#[test]
fn an_edit_that_cannot_be_applied_cleanly_is_refused_before_a_reviewer_sees_it() {
    let doc = agents(DOC);
    for (edits, expected) in [
        (vec![edit(2, 9, "x")], "outside"),
        (vec![edit(3, 1, "x")], "outside"),
        (vec![edit(1, 2, "Run the formatter.")], "change something"),
        (vec![edit(2, 2, "  ")], "needs text"),
        (vec![edit(2, 3, "x"), edit(1, 2, "y")], "in order"),
        (vec![edit(1, 2, "x"), edit(1, 1, "y")], "in order"),
        (
            vec![edit(1, 2, "削除済み: 古い手順")],
            "records what was removed",
        ),
        (vec![], "1..=16"),
    ] {
        let error = validate_edit(&doc, &edits, Vec::new()).err().unwrap();
        assert!(error.contains(expected), "{edits:?}: {error}");
    }
    // A current statement that merely contains a word is not a record of history.
    assert!(validate_edit(&doc, &[edit(1, 2, "ログイン不要で閲覧できる")], Vec::new()).is_ok());

    let huge = format!("Intro.\n\n{}\n", "x".repeat(7_000));
    let doc = agents(&huge);
    let error = validate_edit(&doc, &[edit(1, 2, "short")], Vec::new())
        .err()
        .unwrap();
    assert!(error.contains("cannot be edited"), "{error}");

    // The frontmatter of a skill is outside every paragraph, so no edit can reach it.
    let text = "---\nname: a\ndescription: b\n---\nOnly.\n";
    let skill = file(text, FileKind::Skill, text.len() - "Only.\n".len());
    let moved = validate_edit(&skill, &[edit(0, 1, "Changed.")], Vec::new()).unwrap();
    assert!(
        moved.draft.edits[0].start >= skill.body_start,
        "{:?}",
        moved.draft.edits
    );
}

#[test]
fn an_edit_that_leaves_no_guidance_is_refused_and_points_to_an_advisory() {
    let doc = agents(DOC);
    let all = doc.paragraphs().len();
    for (edits, what) in [
        (vec![edit(0, all, "")], "every paragraph deleted"),
        (vec![edit(0, all, "  \n\n")], "only whitespace left"),
        (vec![edit(0, all, "---")], "only punctuation left"),
    ] {
        let error = validate_edit(&doc, &edits, Vec::new()).err().unwrap();
        assert!(error.contains("advisory"), "{what}: {error}");
    }
    // A skill with one paragraph keeps its frontmatter and still cannot lose its guidance.
    let text = "---\nname: a\ndescription: b\n---\nOnly.\n";
    let skill = file(text, FileKind::Skill, text.len() - "Only.\n".len());
    let error = validate_edit(&skill, &[edit(0, 1, "")], Vec::new())
        .err()
        .unwrap();
    assert!(error.contains("advisory"), "{error}");
    // What is left must tell a reader something: a heading, a comment, a rule or an empty fence
    // is not guidance.
    for left in [
        "# Usage",
        "# Usage\n\n<!-- keep short -->",
        "# Usage\n\n---",
        "## Steps\n\n```\n```",
        "<!--\nRun the formatter.\n-->",
        "Usage\n=====",
        "Usage\n-----",
        "Release notes\nfor the team\n=====",
        "Usage\n=====\n# Notes",
        "Usage\n=====\n\n# Notes",
        "Usage\r\n=====\r\n\r\n# Notes\r\n",
        "Usage\r\n=====\r\n\r\n\r\nNotes\r\n-----\r\n",
        "<h1>Usage</h1>",
        "# Usage\n\n<div>\n<!-- keep short -->\n</div>",
    ] {
        let error = validate_edit(&doc, &[edit(0, all, left)], Vec::new())
            .err()
            .unwrap_or_else(|| panic!("{left:?} was accepted"));
        assert!(error.contains("advisory"), "{left:?}: {error}");
    }
    for left in [
        "Usage\n=====\n\nRun the formatter.",
        "Usage\r\n=====\r\n\r\n# Notes\r\n\r\nRun the formatter.\r\n",
        "<h1>Usage</h1>\n\nRun the formatter.",
        "Run the formatter.\n---\nAsk first.",
        "# Usage\n\nRun the formatter.",
        "# Usage\n\n```sh\ncargo fmt\n```",
    ] {
        assert!(
            validate_edit(&doc, &[edit(0, all, left)], Vec::new()).is_ok(),
            "{left:?}"
        );
    }
    // Deleting all but one paragraph is an ordinary edit.
    assert!(validate_edit(&doc, &[edit(0, all - 1, "")], Vec::new()).is_ok());
}

fn args(
    operation: LessonChange,
    target: &str,
    edits: Vec<ParagraphEdit>,
    refs: Vec<String>,
) -> StackCandidateArgs {
    StackCandidateArgs {
        operation,
        evidence_refs: refs,
        target: Some(target.into()),
        edits,
        reason: "the paragraph repeats another".into(),
        ..Default::default()
    }
}

fn scope(manual: bool, files: Vec<SnapshotFile>) -> FileScopeSnapshot {
    FileScopeSnapshot {
        manual,
        files,
        skipped: Vec::new(),
    }
}

fn check(
    files: Option<&FileScopeSnapshot>,
    staged: &[crate::learning::LessonCandidate],
    args: &StackCandidateArgs,
) -> Result<crate::learning::operations::ValidatedChange, String> {
    crate::learning::operations::validate_candidate(None, files, staged, args)
}

#[test]
fn only_a_job_with_a_file_snapshot_can_stage_a_file_change_and_it_must_cite_the_file() {
    let doc = agents(DOC);
    let reference = doc.reference();
    let job = scope(false, vec![doc.clone()]);
    let good = args(
        LessonChange::FileEdit,
        "f0",
        vec![edit(1, 2, "")],
        vec![reference.clone()],
    );
    // A Done or goal job has no file snapshot: nothing it says can name a file.
    assert!(check(None, &[], &good).is_err());
    let accepted = check(Some(&job), &[], &good).unwrap();
    let draft = accepted.file.expect("a file edit carries its draft");
    assert_eq!(draft.target.key, "AGENTS.md");
    assert_eq!(
        draft.evidence,
        [format!("file:project/AGENTS.md@{}", &doc.digest[..12])],
        "the job-local handle is never stored"
    );
    // The reference of the file is required, and no other file can be named.
    let uncited = args(LessonChange::FileEdit, "f0", vec![edit(1, 2, "")], vec![]);
    assert!(check(Some(&job), &[], &uncited).is_err());
    let unknown = args(
        LessonChange::FileEdit,
        "f9",
        vec![edit(1, 2, "")],
        vec![reference.clone()],
    );
    assert!(check(Some(&job), &[], &unknown).is_err());
    // An advisory carries no edits; one file has one candidate.
    let mut advisory = args(
        LessonChange::Advisory,
        "f0",
        vec![],
        vec![reference.clone()],
    );
    assert!(check(Some(&job), &[], &advisory).is_ok());
    advisory.edits = vec![edit(1, 2, "")];
    assert!(check(Some(&job), &[], &advisory).is_err());
    let staged = crate::learning::LessonCandidate {
        id: "lesson-1".into(),
        content: String::new(),
        evidence_refs: vec![reference.clone()],
        scope: LessonScope::Project,
        change: LessonChange::FileEdit,
        sources: Vec::new(),
        reason: "r".into(),
        file: Some(draft),
    };
    assert!(check(Some(&job), &[staged], &good).is_err());
    // A file edit never carries a lesson body.
    let mut body = good.clone();
    body.content = "a lesson".into();
    assert!(check(Some(&job), &[], &body).is_err());
    // A manual job has no conversation to cite.
    let manual = scope(true, vec![doc]);
    let mut conversation = good.clone();
    conversation.evidence_refs.push("run-2@1:m1:b0".into());
    assert!(check(Some(&manual), &[], &conversation).is_err());
    assert!(check(Some(&manual), &[], &good).is_ok());
}

#[test]
fn a_file_counts_as_inspected_only_once_every_paragraph_was_read() {
    let mut pages = FilePages::default();
    assert!(!pages.record("f0", 0..2, 4));
    assert!(!pages.record("f0", 2..3, 4));
    assert!(pages.record("f0", 3..4, 4));
    assert!(pages.record("f1", 0..0, 0), "an empty file is read at once");
}

fn project_with_files() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::write(root.join("AGENTS.md"), DOC).unwrap();
    let skill = root.join(".agents/skills/release");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: release\ndescription: how to release\n---\nTag it.\n\nPush the tag.\n",
    )
    .unwrap();
    (dir, root)
}

fn with_skills(fixture: &Fixture, dirs: Vec<(SkillScope, PathBuf)>) {
    let source = crate::skill_source::SkillCatalogSource::new(
        config::Config::default(),
        None,
        Vec::new(),
        dirs,
        fixture.runtime.event_bus(),
    );
    fixture.runtime.clone().with_skill_source(Arc::new(source));
}

fn only_instructions() -> FileSelection {
    FileSelection {
        project_instructions: true,
        ..FileSelection::default()
    }
}

#[test]
fn an_automatic_pass_offers_only_the_canonical_roots_project_files() {
    let fixture = Fixture::new();
    let (_dir, root) = project_with_files();
    with_skills(&fixture, Vec::new());
    // A copy under a worktree of the same project is never offered, nor is a symlink.
    let worktree = root.join(".worktrees/lane");
    std::fs::create_dir_all(&worktree).unwrap();
    std::fs::write(worktree.join("AGENTS.md"), "copy\n").unwrap();

    let scope = fixture
        .runtime
        .capture_file_scope(&root, "project", &FileSelection::automatic(), false)
        .expect("files");
    let labels: Vec<_> = scope
        .files
        .iter()
        .map(|file| (file.target.scope, file.target.key.as_str()))
        .collect();
    assert_eq!(
        labels,
        [
            (FileScope::Project, "AGENTS.md"),
            (FileScope::Project, "skill:release")
        ]
    );
    assert!(
        scope.files.iter().all(|file| {
            Path::new(&file.target.path).starts_with(&root)
                && !file.target.path.contains(".worktrees")
        }),
        "{scope:?}"
    );
    assert_eq!(scope.files[0].content, DOC);
    assert_eq!(scope.files[0].digest, content_hash(DOC.as_bytes()));
    // The skill's editable text starts after its frontmatter.
    assert_eq!(scope.files[1].paragraphs().len(), 2);

    std::fs::remove_file(root.join("AGENTS.md")).unwrap();
    test_support::files::symlink_file(worktree.join("AGENTS.md"), root.join("AGENTS.md")).unwrap();
    let scope = fixture
        .runtime
        .capture_file_scope(&root, "project", &FileSelection::automatic(), false)
        .expect("the skill remains");
    assert_eq!(
        scope.files.len(),
        1,
        "a symlinked AGENTS.md is not a target"
    );
}

#[test]
fn a_user_file_is_offered_only_when_a_person_chose_it_and_never_automatically() {
    let fixture = Fixture::new();
    let (dir, root) = project_with_files();
    let home = dir.path().join("home");
    let user_skill = home.join("skills/mine");
    std::fs::create_dir_all(&user_skill).unwrap();
    std::fs::write(
        user_skill.join("SKILL.md"),
        "---\nname: mine\ndescription: mine\n---\nPersonal.\n",
    )
    .unwrap();
    with_skills(&fixture, vec![(SkillScope::User, home.join("skills"))]);

    assert!(
        fixture.runtime.review_targets(&root).iter().any(|target| {
            target.target.scope == FileScope::User && target.target.key == "skill:mine"
        }),
        "the user's skill can be listed"
    );
    let automatic = fixture
        .runtime
        .capture_file_scope(&root, "project", &FileSelection::automatic(), false)
        .unwrap();
    assert!(
        automatic
            .files
            .iter()
            .all(|file| file.target.scope == FileScope::Project)
    );
    let chosen = FileSelection {
        user_files: vec![(FileScope::User, "skill:mine".into())],
        ..FileSelection::default()
    };
    let scope = fixture
        .runtime
        .capture_file_scope(&root, "project", &chosen, true)
        .unwrap();
    assert_eq!(scope.files.len(), 1);
    assert_eq!(scope.files[0].target.scope, FileScope::User);
    assert!(scope.manual);
}

#[test]
fn a_file_that_cannot_be_read_whole_is_skipped_with_its_reason() {
    let fixture = Fixture::new();
    let (_dir, root) = project_with_files();
    std::fs::write(root.join("AGENTS.md"), "x".repeat(70 * 1024)).unwrap();
    let scope = fixture
        .runtime
        .capture_file_scope(&root, "project", &only_instructions(), false)
        .unwrap();
    assert!(scope.files.is_empty());
    assert_eq!(scope.skipped.len(), 1);
    assert!(scope.skipped[0].reason.contains("64 KiB"));

    std::fs::write(
        root.join("AGENTS.md"),
        format!("key {}{}\n", "sk-", "A".repeat(40)),
    )
    .unwrap();
    let scope = fixture
        .runtime
        .capture_file_scope(&root, "project", &only_instructions(), false)
        .unwrap();
    assert!(scope.files.is_empty());
    assert!(scope.skipped[0].reason.contains("credential"));
}

#[tokio::test]
async fn the_file_tool_reads_pages_and_cites_a_file_only_after_all_of_it() {
    let fixture = Fixture::new();
    let (caller, config) = (RunId::new(70), extract_config());
    let doc = agents(DOC);
    let mut snapshot = crate::learning::SourceSnapshot::empty();
    snapshot.files = Some(scope(false, vec![doc.clone()]));
    fixture
        .runtime
        .seed_learning_snapshot(caller, RunId::new(1), Arc::new(snapshot));
    let listing = fixture
        .runtime
        .inspect_file_snapshot(
            caller,
            &config,
            InspectFilesArgs {
                file: None,
                offset: 0,
                limit: 2,
            },
        )
        .unwrap();
    assert_eq!(listing["files"][0]["paragraphs"], 4);
    assert_eq!(listing["files"][0]["reference"], doc.reference());
    let page = |offset| {
        fixture
            .runtime
            .inspect_file_snapshot(
                caller,
                &config,
                InspectFilesArgs {
                    file: Some("f0".into()),
                    offset,
                    limit: 2,
                },
            )
            .unwrap()
    };
    let first = page(0);
    assert_eq!(first["paragraphs"][1]["text"], "Run the formatter.");
    assert_eq!(first["next_offset"], 2);
    // Half of the file is not enough to cite it.
    let whole = StackCandidateArgs {
        operation: LessonChange::Advisory,
        evidence_refs: vec![doc.reference()],
        target: Some("f0".into()),
        reason: "r".into(),
        ..Default::default()
    };
    assert!(
        fixture
            .runtime
            .stack_lesson_candidate(caller, &config, whole.clone())
            .is_err()
    );
    page(2);
    fixture
        .runtime
        .stack_lesson_candidate(caller, &config, whole)
        .expect("every paragraph was read");
    assert!(
        fixture
            .runtime
            .inspect_file_snapshot(
                caller,
                &config,
                InspectFilesArgs {
                    file: Some("f9".into()),
                    offset: 0,
                    limit: 2
                }
            )
            .is_err()
    );
}

fn hold(fixture: &Fixture, key: &str, base: &str, state: &str, slot: i64) {
    let connection = rusqlite::Connection::open(fixture._dir.path().join("learning.db")).unwrap();
    connection
        .execute(
            "INSERT INTO improvement_file_proposals (proposal_id, project, task_id, slot, kind, scope,
                target_kind, target_key, target_label, target_path, base_hash, after_hash, edits_json,
                reason, evidence_json, review_rationale, state, digest, created_at_ns, updated_at_ns)
             VALUES (?1, 'project', ?2, ?3, 'advisory', 'project', 'agents_md', ?4, ?4, '/x', ?5,
                NULL, '[]', 'r', '[]', 'ok', ?6, ?7, 1, 1)",
            rusqlite::params![
                format!("fp-{slot}"),
                format!("task-{slot}"),
                slot,
                key,
                base,
                state,
                "d".repeat(64)
            ],
        )
        .unwrap();
}

#[test]
fn an_automatic_pass_skips_files_with_an_open_or_unchanged_closed_proposal_and_a_manual_one_does_not()
 {
    let fixture = Fixture::new();
    let (_dir, root) = project_with_files();
    with_skills(&fixture, Vec::new());
    let skill_path = root.join(".agents/skills/release/SKILL.md");
    let skill_text = std::fs::read_to_string(&skill_path).unwrap();
    let automatic = |fixture: &Fixture| {
        fixture
            .runtime
            .capture_file_scope(&root, "project", &FileSelection::automatic(), false)
            .map(|scope| {
                scope
                    .files
                    .iter()
                    .map(|file| file.target.key.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    assert_eq!(automatic(&fixture), ["AGENTS.md", "skill:release"]);

    // An open proposal holds its file; a stale one does not.
    hold(
        &fixture,
        "AGENTS.md",
        &content_hash(DOC.as_bytes()),
        "pending",
        1,
    );
    assert_eq!(automatic(&fixture), ["skill:release"]);
    let connection = rusqlite::Connection::open(fixture._dir.path().join("learning.db")).unwrap();
    connection
        .execute("UPDATE improvement_file_proposals SET state='stale'", [])
        .unwrap();
    assert_eq!(automatic(&fixture), ["AGENTS.md", "skill:release"]);

    // A closed proposal holds its file only while the bytes are the ones it was made from.
    hold(
        &fixture,
        "skill:release",
        &content_hash(skill_text.as_bytes()),
        "dismissed",
        2,
    );
    assert_eq!(automatic(&fixture), ["AGENTS.md"]);
    std::fs::write(&skill_path, format!("{skill_text}\nAnd tell the team.\n")).unwrap();
    assert_eq!(automatic(&fixture), ["AGENTS.md", "skill:release"]);

    // A person who asks is not held back by any of it.
    hold(
        &fixture,
        "AGENTS.md",
        &content_hash(DOC.as_bytes()),
        "pending",
        3,
    );
    let manual = fixture
        .runtime
        .capture_file_scope(&root, "project", &FileSelection::automatic(), true)
        .unwrap();
    assert_eq!(manual.files.len(), 2);
    assert!(manual.manual);
}
