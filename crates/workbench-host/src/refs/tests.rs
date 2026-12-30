use std::sync::atomic::{AtomicUsize, Ordering};

use runtime::artifacts::ArtifactRecord;
use storage::pull_requests::{
    DisplayTitle, FetchAttempt, FetchErrorKind, FetchFailure, LinkOrigin, LinkPullRequest,
    PullRequestDisplay, PullRequestFacts, ReviewDecision,
};
use storage::{Storage, StorageConfig};
use workbench_protocol::handshake::WireLimits;
use workbench_protocol::limits::{DEFAULT_FRAME_BYTES, MAX_QUESTION_CONTEXT_REPORTS};
use workbench_protocol::namespaces::QuestionsReply;
use workbench_protocol::namespaces::pull_requests::DiffTotalsView;
use workbench_protocol::views::{
    QuestionContextPlacement, QuestionContextReport, QuestionGroupContextView,
};
use workbench_protocol::wire::{Sequence, UnixMillis};

use super::*;

const ARTIFACT: &str = "artifact-0123456789abcdef0123456789abcdef";

/// Lane threads in project `p`, whose directory is `dir`.
struct Store {
    dir: tempfile::TempDir,
    storage: Storage,
    db: Database,
}

impl Store {
    fn new(threads: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("refs.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let rows: Vec<_> = threads
            .iter()
            .map(|thread| storage::threads::ThreadUpsert {
                thread_id: (*thread).into(),
                project_id: Some("p".into()),
                project_root: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .collect();
        storage.handle().upsert_threads_host(&rows).unwrap();
        let db = Database::open(&config).unwrap();
        Self { dir, storage, db }
    }

    fn link(&self, thread: &str, number: u64) {
        self.storage
            .handle()
            .link_pull_request(LinkPullRequest {
                thread_id: thread.into(),
                key: PullRequestKey::github("owner/repo", number).unwrap(),
                expected_revision: 0,
                at_ns: 1,
            })
            .unwrap();
    }

    fn artifact(&self, thread: &str, id: &str) {
        self.storage
            .handle()
            .record_artifact_ref(storage::artifact_refs::ArtifactRef {
                artifact_id: id.into(),
                sha256: "a".repeat(64),
                thread_id: Some(thread.into()),
                run_id: None,
                recorded_at_ns: 1,
            })
            .unwrap();
    }

    fn collect(&self, collector: &mut Collector, owner: &str, target: &RefTarget) -> usize {
        self.collect_hooked(collector, owner, target, &None)
    }

    fn collect_hooked(
        &self,
        collector: &mut Collector,
        owner: &str,
        target: &RefTarget,
        hook: &RefHook,
    ) -> usize {
        let root = self.dir.path().to_path_buf();
        let root_of = move |_: &ProjectId| Some(root.clone());
        let scope = RefScope {
            owner,
            root_of: &root_of,
        };
        self.db
            .read_snapshot(|db| collector.collect(db, &scope, target, true, hook))
            .unwrap()
    }
}

fn pull(number: u64) -> RefTarget {
    RefTarget::PullRequest {
        key: PullRequestKey::github("owner/repo", number).unwrap(),
    }
}

fn file(id: &str) -> RefTarget {
    RefTarget::Artifact { id: id.into() }
}

fn reason(pending: &Pending) -> Option<RefUnavailableReason> {
    match pending {
        Pending::Done(RefResolution::Unavailable { reason }) => Some(*reason),
        _ => None,
    }
}

fn is_linked(pending: &Pending) -> bool {
    matches!(pending, Pending::Done(RefResolution::PullRequest { .. }))
}

#[test]
fn one_memo_never_answers_one_owner_with_anothers_link_and_repeats_no_lookup() {
    let store = Store::new(&["l1", "l2"]);
    store.link("l1", 7);
    let reads = Arc::new(AtomicUsize::new(0));
    let counted = reads.clone();
    let hook: RefHook = Some(Arc::new(move |_| {
        counted.fetch_add(1, Ordering::SeqCst);
    }));
    for owners in [["l1", "l2"], ["l2", "l1"]] {
        let mut collector = Collector::default();
        let entries = owners.map(|owner| {
            (
                owner,
                store.collect_hooked(&mut collector, owner, &pull(7), &hook),
            )
        });
        let before = reads.load(Ordering::SeqCst);
        for (owner, entry) in entries {
            let again = store.collect_hooked(&mut collector, owner, &pull(7), &hook);
            assert_eq!(again, entry);
        }
        assert_eq!(reads.load(Ordering::SeqCst), before, "nothing read again");
        let resolved = collector.into_entries();
        for (owner, entry) in entries {
            if owner == "l1" {
                assert!(is_linked(&resolved[entry]), "{owners:?}");
            } else {
                assert_eq!(
                    reason(&resolved[entry]),
                    Some(RefUnavailableReason::Unlinked),
                    "{owners:?}"
                );
            }
        }
    }
    assert_eq!(reads.load(Ordering::SeqCst), 2, "one link read per order");
}

#[test]
fn a_deleted_owner_has_neither_its_artifact_nor_its_link_while_another_keeps_its_own() {
    let store = Store::new(&["l1", "l2"]);
    let other = "artifact-ffffffffffffffffffffffffffffffff";
    store.artifact("l1", ARTIFACT);
    store.artifact("l2", other);
    store.link("l1", 7);
    store.link("l2", 7);
    let mut collector = Collector::default();
    let artifact = store.collect(&mut collector, "l1", &file(ARTIFACT));
    let linked = store.collect(&mut collector, "l1", &pull(7));
    let resolved = collector.into_entries();
    assert!(matches!(resolved[artifact], Pending::Artifact { .. }));
    assert!(is_linked(&resolved[linked]));

    // No commit leaves a lane whose own thread is deleted: the family goes together.
    rusqlite::Connection::open(store.dir.path().join("refs.db"))
        .unwrap()
        .execute(
            "INSERT INTO thread_tombstones (thread_id, family_key, deleted_at_ns) \
             VALUES ('l1', 'f', 1)",
            [],
        )
        .unwrap();
    let mut collector = Collector::default();
    let gone = [file(ARTIFACT), pull(7)].map(|target| store.collect(&mut collector, "l1", &target));
    let kept_artifact = store.collect(&mut collector, "l2", &file(other));
    let kept_link = store.collect(&mut collector, "l2", &pull(7));
    let resolved = collector.into_entries();
    for entry in gone {
        assert_eq!(
            reason(&resolved[entry]),
            Some(RefUnavailableReason::NotFound)
        );
    }
    assert!(matches!(resolved[kept_artifact], Pending::Artifact { .. }));
    assert!(is_linked(&resolved[kept_link]));
}

#[test]
fn an_artifact_resolves_only_while_its_owners_project_is_at_the_recorded_root() {
    let store = Store::new(&["l1"]);
    store.artifact("l1", ARTIFACT);
    let recorded = store.dir.path().to_path_buf();
    for (root, admitted) in [
        (Some(recorded.clone()), true),
        (Some(recorded.join("moved")), false),
        (None, false),
    ] {
        let root_of = |_: &ProjectId| root.clone();
        let scope = RefScope {
            owner: "l1",
            root_of: &root_of,
        };
        let mut collector = Collector::default();
        let entry = store
            .db
            .read_snapshot(|db| collector.collect(db, &scope, &file(ARTIFACT), true, &None))
            .unwrap();
        let pending = &collector.into_entries()[entry];
        if admitted {
            assert!(matches!(pending, Pending::Artifact { .. }), "{root:?}");
        } else {
            assert_eq!(
                reason(pending),
                Some(RefUnavailableReason::NotFound),
                "{root:?}"
            );
        }
    }
}

#[test]
fn every_claim_of_one_target_shares_one_entry() {
    let store = Store::new(&["l1"]);
    store.artifact("l1", ARTIFACT);
    store.link("l1", 7);
    let mut collector = Collector::default();
    let artifacts = [(); 3].map(|()| store.collect(&mut collector, "l1", &file(ARTIFACT)));
    let linked = store.collect(&mut collector, "l1", &pull(7));
    assert_eq!(artifacts, [artifacts[0]; 3]);
    assert_ne!(linked, artifacts[0]);
    assert_eq!(collector.into_entries().len(), 2);
}

/// The largest resolution each mapper can produce from stored values.
fn worst_resolutions() -> [RefResolution; 2] {
    let worst = "\"\\".repeat(1024);
    let link = PullRequestLink {
        link_id: u64::MAX,
        thread_id: "l1".into(),
        key: PullRequestKey::github(&format!("o/{}", "r".repeat(100)), u64::from(u32::MAX))
            .unwrap(),
        origin: LinkOrigin::Explicit,
        parent_link_id: None,
        source: None,
        source_unreadable: false,
        created_at_ns: 1,
        link_revision: u64::MAX,
        end: None,
    };
    let snapshot = PullRequestSnapshot {
        key: link.key.clone(),
        facts: Some(PullRequestFacts {
            state: PullRequestState::Open,
            base_branch: worst.clone(),
            head_repository: None,
            head_branch: worst.clone(),
            head_sha: "a".repeat(40),
            checks: Vec::new(),
            checks_complete: true,
            review_decision: ReviewDecision::ChangesRequested,
        }),
        display: PullRequestDisplay {
            title: DisplayTitle::from_untrusted(&worst),
            body: None,
            diff_totals: None,
        },
        fetched_at_ns: Some(1),
        success_seq: 1,
        fetch_seq: 2,
        last_attempt: Some(FetchAttempt {
            seq: 2,
            at_ns: 2,
            failure: Some(FetchFailure {
                kind: FetchErrorKind::Network,
                message: "offline".into(),
            }),
        }),
        consecutive_failures: 1,
    };
    let long = "\"\\".repeat(64);
    let reference = ArtifactRef {
        project: ProjectId::new(&long).unwrap(),
        thread: ThreadId::new(&long).unwrap(),
        artifact_id: ARTIFACT.into(),
        digest: "a".repeat(64),
    };
    let record = ArtifactRecord {
        artifact_id: ARTIFACT.into(),
        sha256: "a".repeat(64),
        media_type: "text/html".into(),
        extension: "html".into(),
        title: worst.clone(),
        caption: None,
        source_path: "page.html".into(),
        byte_len: u64::MAX,
        run_id: "run".into(),
        root_run_id: "run".into(),
        thread_id: Some(long),
        inlined_assets: Vec::new(),
    };
    let mut card = card(&link, Some(&snapshot));
    // The largest card also carries diff totals, which the mapper does not fill yet.
    card.diff_totals = Some(DiffTotalsView::Counts {
        changed_files: u32::MAX,
        additions: u32::MAX,
        deletions: u32::MAX,
    });
    [
        RefResolution::PullRequest { card },
        RefResolution::Artifact {
            metadata: metadata(reference, &record),
        },
    ]
}

#[test]
fn the_largest_question_context_the_mappers_can_build_fits_one_frame() {
    let [pull_request, artifact] = worst_resolutions();
    let repository = format!("o/{}", "r".repeat(100));
    let claims = [
        (
            LaneReportArtifactRef::Typed(LaneArtifactRef::PullRequest {
                repo: format!("{repository:<512}"),
                number: u64::from(u32::MAX),
            }),
            pull_request,
        ),
        (
            LaneReportArtifactRef::Typed(LaneArtifactRef::Artifact {
                id: ARTIFACT.into(),
            }),
            artifact,
        ),
    ];
    for (stored, resolution) in claims {
        let shown = report_ref_view(&stored);
        assert!(wireable(&stored, &shown));
        let refs = ReportRefs {
            refs: vec![(shown, Some(0)); MAX_LANE_REPORT_REFS],
            unreadable: 0,
        }
        .resolved(std::slice::from_ref(&resolution));
        let report = QuestionContextReport {
            lane_thread: ThreadId::new("\"".repeat(128)).unwrap(),
            seq: Sequence(u64::MAX),
            placement: QuestionContextPlacement::Before,
            explicit: true,
            summary: text(&"\"".repeat(2048), 1024),
            created_at: UnixMillis(u64::MAX),
            refs,
            unreadable_refs: 0,
        };
        let view = QuestionGroupContextView {
            group: workbench_protocol::ids::QuestionGroupId::new("\"".repeat(128)).unwrap(),
            reports: vec![report; MAX_QUESTION_CONTEXT_REPORTS],
            unreadable_reports: u32::MAX,
            refs: Vec::new(),
            unreadable_refs: 0,
        };
        let reply = QuestionsReply::GroupContext(view);
        reply.validate(&WireLimits::default()).unwrap();
        let size = serde_json::to_vec(&reply).unwrap().len();
        assert!(size < DEFAULT_FRAME_BYTES as usize - 1024, "{size}");
    }
}

// Given: stored references of a lead's group to its own artifact, a managed lane's and another
// conversation's / When: the group is read, then again with the lane's row unreadable / Then:
// each is judged alone and only the lane's own becomes unreadable
#[test]
fn a_question_artifact_is_checked_against_its_scope_alone() {
    let store = Store::new(&["lead", "other"]);
    store
        .storage
        .handle()
        .create_lane(storage::lanes::NewLane {
            lane_id: "lane-1".into(),
            thread_id: "l1".into(),
            origin_thread_id: "lead".into(),
            origin_run_id: "run".into(),
            creation_key: "open".into(),
            brief: storage::lanes::LaneBrief {
                verification_requirements: Default::default(),
                objective: "implement".into(),
                inputs: vec![],
                deliverables: vec![],
                acceptance_criteria: vec!["verified".into()],
                constraints: vec![],
                workspace: Default::default(),
                report_policy: storage::lanes::LanePolicy::Attached,
            },
            start_seed: "seed".into(),
            project_id: Some("p".into()),
            project_root: Some(store.dir.path().to_string_lossy().into_owned()),
            title: None,
            at_ns: 1,
        })
        .unwrap();
    let id = |digit: char| format!("artifact-{}", digit.to_string().repeat(32));
    for (digit, owner) in [('a', "lead"), ('b', "l1"), ('c', "other")] {
        store.artifact(owner, &id(digit));
    }
    let sql = rusqlite::Connection::open(store.dir.path().join("refs.db")).unwrap();
    // The rows alone: reading references needs no question.
    sql.pragma_update(None, "foreign_keys", false).unwrap();
    for (position, (digit, owner)) in [('a', "lead"), ('b', "l1"), ('c', "other")]
        .into_iter()
        .enumerate()
    {
        sql.execute(
            "INSERT INTO user_question_refs(first_question_id,position,kind,target,origin) \
             VALUES ('question-g-0',?1,'artifact',?2,'lead')",
            rusqlite::params![
                position,
                serde_json::json!({"id": id(digit), "owner_thread": owner}).to_string()
            ],
        )
        .unwrap();
    }
    let read = || {
        let root = store.dir.path().to_path_buf();
        let root_of = move |_: &ProjectId| Some(root.clone());
        let mut request = RefRead {
            collector: Collector::default(),
            allowed: true,
            root_of: &root_of,
            hook: &None,
        };
        let refs = store
            .db
            .read_snapshot(|db| request.question_refs(db, "lead", "qgroup-g"))
            .unwrap();
        // What is left to phase 2 is an artifact the database admits.
        let resolutions: Vec<_> = request
            .collector
            .into_entries()
            .into_iter()
            .map(|pending| match pending {
                Pending::Done(resolution) => Some(resolution),
                Pending::Artifact { .. } => None,
            })
            .map(|done| {
                done.unwrap_or(RefResolution::Unavailable {
                    reason: RefUnavailableReason::Unverified,
                })
            })
            .collect();
        refs.resolved(&resolutions)
            .into_iter()
            .map(|view| match view.resolution {
                RefResolution::Unavailable { reason } => reason,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>()
    };
    use RefUnavailableReason::{NotFound, Unreadable, Unverified};
    assert_eq!(read(), [Unverified, Unverified, NotFound]);
    sql.execute(
        "UPDATE lanes SET brief_json='[invalid' WHERE lane_id='lane-1'",
        [],
    )
    .unwrap();
    assert_eq!(read(), [Unverified, Unreadable, NotFound]);
}
