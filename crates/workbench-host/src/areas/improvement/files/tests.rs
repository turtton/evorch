//! The host's handling of file proposals over a real database and real files.
use super::*;
use std::sync::{Arc, Barrier};
use storage::file_proposals::{FileEditRange, content_hash};
use workbench_protocol::ids::{OperationId, ProjectId};

struct NoModel;
#[async_trait::async_trait]
impl runtime::AgentModel for NoModel {
    async fn complete(
        &self,
        _: &runtime::AgentInvocationContext,
        _: runtime::Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, runtime::RuntimeError> {
        unreachable!("file review tests start no model request")
    }
    fn selected_model(&self, _: runtime::Role, _: Option<&str>) -> String {
        "unused".into()
    }
}

const PROJECT: &str = "acme/widgets";
const BEFORE: &str = "Run the formatter.\n\nAsk before pushing.\n";
const AFTER: &str = "Run the formatter before committing.\n\nAsk before pushing.\n";
const DIGEST: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

/// What a test runtime is built from.
struct Parts<'a> {
    dir: &'a Path,
    root: &'a Path,
    database: &'a Path,
    storage: &'a storage::StorageHandle,
    bus: &'a Arc<event_bus::EventBus>,
}

mod cache;

struct World {
    review: InstructionReview,
    root: PathBuf,
    database: PathBuf,
    _dir: tempfile::TempDir,
    _storage: storage::Storage,
}

impl World {
    fn new() -> Self {
        Self::with_runtime(|parts| {
            AgentRuntime::new(
                parts.bus.clone(),
                Arc::new(tools::ToolExecutor::new(parts.bus.clone())),
                Arc::new(NoModel),
            )
            .with_learning(runtime::memory_queue::LearningSettings {
                writer: parts.storage.clone(),
                storage: storage::StorageConfig {
                    db_path: parts.database.to_path_buf(),
                    ..Default::default()
                },
                project: PROJECT.into(),
                quick: runtime::ModelPreference {
                    profile: "quick".into(),
                    model: None,
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                },
            })
        })
    }

    /// A world whose runtime `make` builds from the pieces it is given.
    fn with_runtime(make: impl FnOnce(&Parts<'_>) -> AgentRuntime) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo").canonicalize_or_create();
        std::fs::write(root.join("AGENTS.md"), BEFORE).unwrap();
        let database = dir.path().join("test.sqlite");
        let storage = storage::Storage::open(storage::StorageConfig {
            db_path: database.clone(),
            ..Default::default()
        })
        .unwrap();
        let bus = Arc::new(event_bus::EventBus::new(1024));
        let runtime = make(&Parts {
            dir: dir.path(),
            root: &root,
            database: &database,
            storage: &storage.handle(),
            bus: &bus,
        });
        let review = InstructionReview::new(
            runtime,
            storage.handle(),
            database.clone(),
            Arc::new(|_: &Path| PROJECT.to_owned()),
            true,
        );
        Self {
            review,
            root,
            database,
            _dir: dir,
            _storage: storage,
        }
    }

    fn path(&self) -> PathBuf {
        self.root.join("AGENTS.md")
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }

    /// A reviewed proposal, as publication leaves it.
    fn seed(&self, id: &str, kind: &str, base: &str, state: &str) -> FileProposalId {
        let edits = vec![FileEditRange {
            start: 0,
            end: "Run the formatter.".len(),
            original: "Run the formatter.".into(),
            text: "Run the formatter before committing.".into(),
        }];
        self.seed_edits(id, kind, base, state, edits)
    }

    fn seed_edits(
        &self,
        id: &str,
        kind: &str,
        base: &str,
        state: &str,
        edits: Vec<FileEditRange>,
    ) -> FileProposalId {
        let after = (kind == "file_edit").then(|| content_hash(AFTER.as_bytes()));
        let connection = rusqlite::Connection::open(&self.database).unwrap();
        connection
            .execute(
                "INSERT INTO improvement_file_proposals (proposal_id, project, task_id, slot, kind,
                    scope, target_kind, target_key, target_label, target_path, base_hash, after_hash,
                    edits_json, reason, evidence_json, review_rationale, state, digest, created_at_ns,
                    updated_at_ns)
                 VALUES (?1, ?2, ?3, 0, ?4, 'project', 'agents_md', 'AGENTS.md', 'AGENTS.md', ?5,
                    ?6, ?7, ?8, 'Two sentences say the same thing.', '[]', 'checked', ?9, ?10, 1, 1)",
                rusqlite::params![
                    id,
                    PROJECT,
                    format!("task-{id}"),
                    kind,
                    self.path().to_str().unwrap(),
                    base,
                    after,
                    if kind == "file_edit" {
                        serde_json::to_string(&edits).unwrap()
                    } else {
                        "[]".into()
                    },
                    state,
                    DIGEST,
                ],
            )
            .unwrap();
        FileProposalId::new(id).unwrap()
    }

    fn pending(&self, id: &str) -> FileProposalId {
        self.seed(id, "file_edit", &content_hash(BEFORE.as_bytes()), "pending")
    }

    fn decide(
        &self,
        proposal: &FileProposalId,
        operation: &str,
        digest: &str,
    ) -> DecideFileProposal {
        // What a person confirms is the preview as it is now.
        let preview_digest = self
            .review
            .get(
                &self.root,
                &GetFileProposal {
                    project: ProjectId::new("p").unwrap(),
                    proposal: proposal.clone(),
                },
            )
            .ok()
            .and_then(|detail| detail.preview_digest);
        DecideFileProposal {
            preview_digest,
            ..self.decide_without_preview(proposal, operation, digest)
        }
    }

    fn decide_without_preview(
        &self,
        proposal: &FileProposalId,
        operation: &str,
        digest: &str,
    ) -> DecideFileProposal {
        DecideFileProposal {
            operation_id: OperationId::new(operation).unwrap(),
            project: ProjectId::new("p").unwrap(),
            proposal: proposal.clone(),
            expected_digest: digest.into(),
            preview_digest: None,
        }
    }

    fn state(&self, proposal: &FileProposalId) -> ProposalState {
        let detail = self
            .review
            .get(
                &self.root,
                &GetFileProposal {
                    project: ProjectId::new("p").unwrap(),
                    proposal: proposal.clone(),
                },
            )
            .unwrap();
        detail.summary.state
    }
}

trait CreateDir {
    fn canonicalize_or_create(self) -> PathBuf;
}
impl CreateDir for PathBuf {
    fn canonicalize_or_create(self) -> PathBuf {
        std::fs::create_dir_all(&self).unwrap();
        self.canonicalize().unwrap()
    }
}

#[tokio::test]
async fn a_confirmed_edit_writes_exactly_the_previewed_bytes_once() {
    let world = World::new();
    let id = world.pending("fp-1");
    let decided = world
        .review
        .confirm(&world.root, &world.decide(&id, "op-1", DIGEST))
        .unwrap();
    assert_eq!(decided.state, ProposalState::Applied);
    assert!(decided.changed);
    assert_eq!(world.text(), AFTER);
    // A resend of the same operation neither writes nor reports a change.
    let again = world
        .review
        .confirm(&world.root, &world.decide(&id, "op-1", DIGEST))
        .unwrap();
    assert_eq!(
        (again.state, again.changed),
        (ProposalState::Applied, false)
    );
    assert_eq!(world.text(), AFTER);
}

#[tokio::test]
async fn a_digest_the_person_did_not_see_writes_nothing() {
    let world = World::new();
    let a = world.pending("fp-a");
    let _b = world.pending("fp-b");
    let wrong = "e".repeat(64);
    let error = world
        .review
        .confirm(&world.root, &world.decide(&a, "op-1", &wrong))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRevision);
    assert_eq!(world.text(), BEFORE);
    assert_eq!(world.state(&a), ProposalState::Pending);
}

#[tokio::test]
async fn an_advisory_can_be_read_and_closed_but_never_confirmed() {
    let world = World::new();
    let id = world.seed(
        "fp-adv",
        "advisory",
        &content_hash(BEFORE.as_bytes()),
        "pending",
    );
    let error = world
        .review
        .confirm(&world.root, &world.decide(&id, "op-1", DIGEST))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(world.text(), BEFORE);
    let closed = world
        .review
        .dismiss(&world.root, &world.decide(&id, "op-2", DIGEST))
        .unwrap();
    assert_eq!(closed.state, ProposalState::Dismissed);
    assert!(world.review.list(&world.root).unwrap().proposals.is_empty());
}

#[tokio::test]
async fn a_file_edited_since_the_review_is_stale_and_keeps_the_edit() {
    let world = World::new();
    let id = world.pending("fp-1");
    let seen = world.decide(&id, "op-1", DIGEST);
    std::fs::write(world.path(), "Someone rewrote this.\n").unwrap();
    let decided = world.review.confirm(&world.root, &seen).unwrap();
    assert_eq!(decided.state, ProposalState::Stale);
    assert_eq!(world.text(), "Someone rewrote this.\n");
    // Stale holds nothing back: the next automatic review may take the file up again.
    let holds = storage::Database::open(&storage::StorageConfig {
        db_path: world.database.clone(),
        ..Default::default()
    })
    .unwrap()
    .file_target_holds(PROJECT)
    .unwrap();
    assert!(holds.is_empty(), "{holds:?}");
}

#[tokio::test]
async fn a_link_in_place_of_the_file_is_not_written_through() {
    let world = World::new();
    let id = world.pending("fp-1");
    let seen = world.decide(&id, "op-1", DIGEST);
    let elsewhere = world.root.join("elsewhere.md");
    std::fs::write(&elsewhere, BEFORE).unwrap();
    std::fs::remove_file(world.path()).unwrap();
    test_support::files::symlink_file(&elsewhere, world.path()).unwrap();
    let decided = world.review.confirm(&world.root, &seen).unwrap();
    assert_eq!(decided.state, ProposalState::Stale);
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), BEFORE);
    assert!(
        std::fs::symlink_metadata(world.path())
            .unwrap()
            .is_symlink()
    );
}

#[tokio::test]
async fn a_proposal_for_another_file_than_the_one_found_is_stale() {
    let world = World::new();
    let id = world.pending("fp-1");
    let seen = world.decide(&id, "op-1", DIGEST);
    let connection = rusqlite::Connection::open(&world.database).unwrap();
    connection
        .execute(
            "UPDATE improvement_file_proposals SET target_path='/elsewhere/AGENTS.md'",
            [],
        )
        .unwrap();
    let decided = world.review.confirm(&world.root, &seen).unwrap();
    assert_eq!(decided.state, ProposalState::Stale);
    assert_eq!(world.text(), BEFORE);
}

#[tokio::test]
async fn two_confirmations_at_once_write_one_result() {
    let world = Arc::new(World::new());
    let id = world.pending("fp-1");
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = ["op-1", "op-2"]
        .into_iter()
        .map(|operation| {
            let (world, id, barrier) = (world.clone(), id.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                world
                    .review
                    .confirm(&world.root, &world.decide(&id, operation, DIGEST))
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert_eq!(world.text(), AFTER);
    assert_eq!(world.state(&id), ProposalState::Applied);
}

#[tokio::test]
async fn an_interrupted_apply_is_accounted_for_by_the_bytes_and_never_rewritten() {
    for (content, expected) in [
        (AFTER, ProposalState::Applied),
        (BEFORE, ProposalState::Pending),
        ("something else\n", ProposalState::Stale),
    ] {
        let world = World::new();
        let id = world.seed(
            "fp-1",
            "file_edit",
            &content_hash(BEFORE.as_bytes()),
            "applying",
        );
        let connection = rusqlite::Connection::open(&world.database).unwrap();
        connection
            .execute(
                "UPDATE improvement_file_proposals SET apply_operation_id='op-1'",
                [],
            )
            .unwrap();
        std::fs::write(world.path(), content).unwrap();
        world.review.recover();
        assert_eq!(world.state(&id), expected, "{content:?}");
        assert_eq!(world.text(), content, "recovery never writes");
    }
}

#[tokio::test]
async fn only_user_files_the_core_lists_can_be_chosen_for_a_review() {
    let world = World::new();
    let start = StartInstructionReview {
        operation_id: OperationId::new("review-1").unwrap(),
        project: ProjectId::new("p").unwrap(),
        memory: false,
        project_instructions: false,
        project_skills: false,
        user_files: vec![
            workbench_protocol::namespaces::improvement::files::ReviewFileRef {
                key: "skill:not-listed".into(),
            },
        ],
    };
    let error = world.review.start(&world.root, &start).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
}

#[tokio::test]
async fn the_diff_shows_what_goes_and_what_comes_whole() {
    let world = World::new();
    let id = world.pending("fp-1");
    let detail = world
        .review
        .get(
            &world.root,
            &GetFileProposal {
                project: ProjectId::new("p").unwrap(),
                proposal: id,
            },
        )
        .unwrap();
    assert!(!detail.truncated);
    assert_eq!(detail.location, "AGENTS.md");
    let lines: Vec<_> = detail.hunks[0]
        .lines
        .iter()
        .map(|line| (line.kind, line.text.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            (DiffLineKind::Removed, "Run the formatter."),
            (DiffLineKind::Added, "Run the formatter before committing."),
            (DiffLineKind::Context, "Ask before pushing."),
        ]
    );
}

#[tokio::test]
async fn the_same_sentence_under_two_headings_is_told_apart_by_place_and_context() {
    let world = World::new();
    let file = "# Setup\n\nRun the formatter.\n\nInstall the hooks.\n\n# Release\n\nRun the formatter.\n\nTag it.\n";
    std::fs::write(world.path(), file).unwrap();
    // The edit is the second copy, under "Release".
    let start = file.rfind("Run the formatter.").unwrap();
    let id = world.seed_edits(
        "fp-2",
        "file_edit",
        &content_hash(file.as_bytes()),
        "pending",
        vec![FileEditRange {
            start,
            end: start + "Run the formatter.".len(),
            original: "Run the formatter.".into(),
            text: "Run the formatter before committing.".into(),
        }],
    );
    let get = |id: &FileProposalId| {
        world
            .review
            .get(
                &world.root,
                &GetFileProposal {
                    project: ProjectId::new("p").unwrap(),
                    proposal: id.clone(),
                },
            )
            .unwrap()
    };
    let hunk = &get(&id).hunks[0];
    assert_eq!(hunk.start_line, Some(9), "the line of the second copy");
    assert_eq!(hunk.heading.as_deref(), Some("# Release"));
    let lines: Vec<_> = hunk
        .lines
        .iter()
        .map(|line| (line.kind, line.text.as_str()))
        .collect();
    assert_eq!(
        lines,
        [
            (DiffLineKind::Context, "Install the hooks."),
            (DiffLineKind::Context, "# Release"),
            (DiffLineKind::Removed, "Run the formatter."),
            (DiffLineKind::Added, "Run the formatter before committing."),
            (DiffLineKind::Context, "Tag it."),
        ],
        "the lines around it are the ones under Release, not Setup"
    );
    // Once the file is no longer the one reviewed, nothing claims to know the place.
    std::fs::write(world.path(), format!("{file}Another rule.\n")).unwrap();
    let hunk = &get(&id).hunks[0];
    assert_eq!((hunk.start_line, hunk.heading.as_deref()), (None, None));
    assert!(
        hunk.lines
            .iter()
            .all(|line| line.kind != DiffLineKind::Context)
    );
}

#[tokio::test]
async fn a_review_is_read_from_its_learning_job_and_only_for_its_own_project() {
    let world = World::new();
    let queue = world.review.runtime.learning_job_queue().unwrap();
    let admit = |project: &str, task: &str| {
        queue
            .admit(runtime::learning_jobs::AdmitRequest {
                task_id: task.into(),
                roots: Vec::new(),
                goal: false,
                boundary: true,
                daily_limit: 100,
                project: project.into(),
                source_run_id: format!("run-{task}"),
                prompt: "p".into(),
                evidence_json: "{}".into(),
                progress: Vec::new(),
            })
            .unwrap()
    };
    admit(PROJECT, "task-fp-1");
    admit("another/project", "task-other");
    let status = |job: &str| {
        world.review.job_status(
            &world.root,
            &workbench_protocol::namespaces::improvement::files::GetReviewJob {
                project: ProjectId::new("p").unwrap(),
                job: job.into(),
            },
        )
    };
    use workbench_protocol::namespaces::improvement::files::ReviewJobState;
    let waiting = status("task-fp-1").unwrap();
    assert_eq!(
        (waiting.state, waiting.proposals),
        (ReviewJobState::Running, 0)
    );
    // A proposal the job published is counted; the count belongs to that job alone.
    world.pending("fp-1");
    assert_eq!(status("task-fp-1").unwrap().proposals, 1);
    queue.abandon("task-fp-1", "stopped").unwrap();
    assert_eq!(status("task-fp-1").unwrap().state, ReviewJobState::Stopped);
    // Another project's job, and a job nobody knows, are both unknown here.
    assert_eq!(status("task-other").unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(status("task-none").unwrap_err().code, ErrorCode::NotFound);
}

#[tokio::test]
async fn a_change_whose_place_was_not_shown_is_never_confirmed() {
    let world = World::new();
    let id = world.pending("fp-1");
    let read = |world: &World| {
        world
            .review
            .get(
                &world.root,
                &GetFileProposal {
                    project: ProjectId::new("p").unwrap(),
                    proposal: id.clone(),
                },
            )
            .unwrap()
    };
    let shown = read(&world).preview_digest.expect("the place is known");
    // The file is edited outside: the preview cannot say where the change stands.
    std::fs::write(world.path(), "Someone rewrote this.\n").unwrap();
    assert!(read(&world).preview_digest.is_none());
    // The edit is undone, so the bytes are the reviewed ones again. A confirmation without the
    // digest of a preview with its place, or built on the earlier one, is read again first
    // and nothing is recorded or written.
    std::fs::write(world.path(), BEFORE).unwrap();
    for preview in [None, Some("0".repeat(64))] {
        let refused = world
            .review
            .confirm(
                &world.root,
                &DecideFileProposal {
                    preview_digest: preview,
                    ..world.decide_without_preview(&id, "op-1", DIGEST)
                },
            )
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::StaleRevision);
        assert_eq!(world.text(), BEFORE);
        assert_eq!(world.state(&id), ProposalState::Pending);
    }
    // Read again, the same preview has its place and can be confirmed.
    assert_eq!(read(&world).preview_digest, Some(shown.clone()));
    let decided = world
        .review
        .confirm(
            &world.root,
            &DecideFileProposal {
                preview_digest: Some(shown),
                ..world.decide_without_preview(&id, "op-2", DIGEST)
            },
        )
        .unwrap();
    assert_eq!(decided.state, ProposalState::Applied);
    assert_eq!(world.text(), AFTER);
}

#[tokio::test]
async fn a_long_heading_does_not_make_the_detail_unreadable() {
    let world = World::new();
    let heading = format!("# {}", "h".repeat(5000));
    let file = format!("{heading}\n\nRun the formatter.\n\nAsk before pushing.\n");
    std::fs::write(world.path(), &file).unwrap();
    let start = file.find("Run the formatter.").unwrap();
    let id = world.seed_edits(
        "fp-3",
        "file_edit",
        &content_hash(file.as_bytes()),
        "pending",
        vec![FileEditRange {
            start,
            end: start + "Run the formatter.".len(),
            original: "Run the formatter.".into(),
            text: "Run the formatter before committing.".into(),
        }],
    );
    let detail = world
        .review
        .get(
            &world.root,
            &GetFileProposal {
                project: ProjectId::new("p").unwrap(),
                proposal: id,
            },
        )
        .unwrap();
    detail.validate().unwrap();
    assert_eq!(detail.hunks[0].start_line, Some(3));
    assert!(detail.hunks[0].heading.as_ref().unwrap().len() <= 2048);
    assert!(detail.preview_digest.is_some());
}

#[tokio::test]
async fn an_apply_cut_off_after_the_directory_moved_is_never_accounted_as_applied() {
    let world = World::new();
    let id = world.pending("fp-1");
    let decide = world.decide(&id, "op-1", DIGEST);
    // The receipt was written and the host stopped; the directory the file was in is gone
    // from its reviewed place, wherever the exchange went.
    world
        ._storage
        .handle()
        .write_file_proposal(
            Write::BeginApply {
                project: PROJECT.into(),
                id: id.as_str().to_owned(),
                expected_digest: DIGEST.into(),
                operation_id: decide.operation_id.as_str().to_owned(),
            },
            SystemTime::now(),
        )
        .unwrap();
    let moved = world.root.with_file_name("moved-away");
    std::fs::create_dir(&moved).unwrap();
    std::fs::rename(world.path(), moved.join("AGENTS.md")).unwrap();
    std::fs::write(moved.join("AGENTS.md"), AFTER).unwrap();
    world.review.recover();
    assert_ne!(world.state(&id), ProposalState::Applied);
    assert_eq!(world.state(&id), ProposalState::Stale);
    assert!(!world.path().exists());
}

#[tokio::test]
async fn a_file_put_back_after_the_first_look_is_not_written_without_its_preview() {
    let mut world = World::new();
    let id = world.pending("fp-1");
    let seen = world.decide(&id, "op-1", DIGEST);
    std::fs::write(world.path(), "Someone rewrote this.\n").unwrap();
    // Right after the first look, the file is put back to the bytes the change was made from:
    // had the write looked again it would find them and no preview of the place was checked.
    let path = world.path();
    world.review.after_first_look = Some(Arc::new(move || {
        std::fs::write(&path, BEFORE).unwrap();
    }));
    let decided = world.review.confirm(&world.root, &seen).unwrap();
    assert_eq!(decided.state, ProposalState::Stale);
    assert_eq!(world.state(&id), ProposalState::Stale);
    assert_eq!(world.text(), BEFORE, "nothing was written");
}
