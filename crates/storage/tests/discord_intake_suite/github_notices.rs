//! GitHub intake polling state: rounds, claims, adoption, the wake budget and damaged rows.
//! Every time is given explicitly.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use storage::github_binding::{
    GithubBindingIdentity, GithubExpect, GithubObserveOutcome, ObservedBinding, ObservedGithub,
};
use storage::github_notice::*;
use storage::thread_index::*;
use storage::{Database, Storage, StorageConfig, StorageError, StorageHandle};

const HOUR: i64 = 3_600_000_000_000;
const MINUTE: i64 = HOUR / 60;
const NOW: i64 = 1_000 * HOUR;
const REPO: &str = "o/r";

struct Fixture {
    storage: Storage,
    reader: Database,
    config: StorageConfig,
    _dir: tempfile::TempDir,
}

impl Fixture {
    /// Two usable bindings, `a` and `b`, each with its own intake thread and one repository.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = StorageConfig {
            db_path: dir.path().join("github.db"),
            ..Default::default()
        };
        let storage = Storage::open(config.clone()).unwrap();
        let reader = Database::open(&config).unwrap();
        let fixture = Self {
            storage,
            reader,
            config,
            _dir: dir,
        };
        fixture.observe(&[bound("a", &[REPO]), bound("b", &[REPO])]);
        fixture
    }

    fn handle(&self) -> StorageHandle {
        self.storage.handle()
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.config.db_path).unwrap()
    }

    fn observe(&self, bindings: &[ObservedBinding]) {
        self.observe_as(true, bindings);
    }

    fn observe_as(&self, enumerable: bool, bindings: &[ObservedBinding]) {
        let outcome = self
            .handle()
            .github_observe_commit(ObservedGithub {
                enumerable,
                bindings: bindings.to_vec(),
            })
            .unwrap();
        assert!(matches!(outcome, GithubObserveOutcome::Committed { .. }));
    }

    fn expect(&self, key: &str) -> GithubExpect {
        let row = self.reader.github_binding_row(key).unwrap().unwrap();
        GithubExpect {
            binding_key: row.binding_key,
            generation: row.generation,
            config_revision: row.config_revision,
        }
    }

    fn commit(&self, key: &str) -> RoundCommit {
        RoundCommit {
            expect: self.expect(key),
            intake_thread: thread(key),
            scans: vec![scan(REPO, Some("c1"))],
            notices: Vec::new(),
            rotation: 1,
            now_ns: NOW,
        }
    }

    fn round(&self, key: &str, notices: Vec<GithubNoticeInput>) -> GithubRoundTx {
        self.handle()
            .github_commit_round(RoundCommit {
                notices,
                ..self.commit(key)
            })
            .unwrap()
    }

    fn plan(&self, key: &str) -> GithubRoundPlan {
        self.handle().github_round_plan(key.into()).unwrap()
    }

    fn request(&self, key: &str) -> ClaimRequest {
        ClaimRequest {
            expect: self.expect(key),
            intake_thread: thread(key),
            run_id: run(key),
            repos: vec![REPO.into()],
            ignore: Vec::new(),
            blocked: Vec::new(),
            viewer_login: None,
            viewer_fence: None,
            wakes_per_hour: 6,
            now_ns: NOW,
        }
    }

    fn claim(&self, request: ClaimRequest) -> GithubClaimTx {
        self.handle().github_claim_notices(request).unwrap()
    }

    fn outcome(&self, request: ClaimRequest) -> GithubClaimOutcome {
        self.claim(request).outcome
    }

    /// The claim as the adoption takes it.
    fn claimed(&self, request: ClaimRequest) -> GithubNoticeClaim {
        let claim = GithubNoticeClaim {
            expect: request.expect.clone(),
            intake_thread: request.intake_thread.clone(),
            run_id: request.run_id.clone(),
            round_seq: None,
            viewer_fence: request.viewer_fence.clone(),
            notices: Vec::new(),
            inbox: Vec::new(),
        };
        match self.outcome(request) {
            GithubClaimOutcome::Claimed {
                round_seq,
                notices,
                inbox,
                ..
            } => GithubNoticeClaim {
                round_seq,
                notices,
                inbox,
                ..claim
            },
            other => panic!("expected a claim, got {other:?}"),
        }
    }

    fn adopt(&self, claim: &GithubNoticeClaim) -> Result<Option<SnapshotReceipt>, StorageError> {
        let saved: Option<u64> = self
            .sql()
            .query_row(
                "SELECT snapshot_revision FROM run_contexts WHERE run_id = ?1",
                [&claim.run_id],
                |row| row.get(0),
            )
            .ok();
        self.handle()
            .adopt_github_batch(claim.clone(), write(saved, claim), NOW)
    }

    fn count(&self, sql: &str) -> i64 {
        self.sql().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn slots(&self) -> i64 {
        self.count("SELECT count(*) FROM github_wake_slots")
    }

    fn numbers(&self, key: &str, state: &str) -> Vec<i64> {
        self.sql()
            .prepare(
                "SELECT number FROM github_notices WHERE binding_key = ?1 AND state = ?2 \
                 ORDER BY seq",
            )
            .unwrap()
            .query_map([key, state], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn cursors(&self, key: &str) -> Vec<(String, Option<String>)> {
        self.sql()
            .prepare(
                "SELECT repo, cursor FROM github_scan_state WHERE binding_key = ?1 ORDER BY repo",
            )
            .unwrap()
            .query_map([key], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn token(&self, key: &str) -> (i64, i64) {
        self.sql()
            .query_row(
                "SELECT round_seq, delivered_round_seq FROM github_poll_state WHERE binding_key = ?1",
                [key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    /// Writes around the table's constraints.
    fn damage(&self, sql: &str) {
        let connection = self.sql();
        connection
            .pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        assert!(connection.execute(sql, []).unwrap() > 0, "{sql}");
    }

    fn slot(&self, id: &str, key: &str, at: &str) {
        self.damage(&format!(
            "INSERT INTO github_wake_slots VALUES ('{id}',{key},'run',1,{at})"
        ));
    }
}

fn thread(key: &str) -> String {
    format!("thread-{key}")
}

fn run(key: &str) -> String {
    format!("run-{key}")
}

fn bound(key: &str, repos: &[&str]) -> ObservedBinding {
    ObservedBinding {
        binding_key: key.into(),
        identity: Some(GithubBindingIdentity {
            project_root: format!("/projects/{key}"),
            intake_thread: Some(thread(key)),
        }),
        repos: Some(repos.iter().map(|repo| (*repo).to_owned()).collect()),
        lead: None,
        config_fp: format!("fp {repos:?}"),
    }
}

fn scan(repo: &str, cursor: Option<&str>) -> GithubScanRow {
    GithubScanRow {
        repo: repo.into(),
        kind: GithubItemKind::Issue,
        cursor: cursor.map(str::to_owned),
    }
}

fn item(number: u32, author: Option<&str>) -> GithubNoticeInput {
    GithubNoticeInput {
        repo: REPO.into(),
        kind: GithubItemKind::Issue,
        number,
        created_at: Some("2027-01-01T00:00:00Z".into()),
        author_login: author.map(str::to_owned),
    }
}

fn items(numbers: impl IntoIterator<Item = u32>) -> Vec<GithubNoticeInput> {
    numbers
        .into_iter()
        .map(|number| item(number, Some("alice")))
        .collect()
}

fn claimed_numbers(claim: &GithubNoticeClaim) -> Vec<u32> {
    claim.notices.iter().map(|notice| notice.number).collect()
}

fn diagnostic(code: &'static str, binding: Option<&str>, rows: usize) -> GithubRowDiagnostic {
    GithubRowDiagnostic {
        code,
        binding: binding.map(str::to_owned),
        rows,
    }
}

fn quarantined(binding: Option<&str>, rows: usize) -> GithubRowDiagnostic {
    diagnostic(GithubRowDiagnostic::QUARANTINED, binding, rows)
}

fn write(expected: Option<u64>, claim: &GithubNoticeClaim) -> SnapshotWrite {
    SnapshotWrite {
        record: storage::RunContextRecord {
            run_id: claim.run_id.clone(),
            role: "Orchestrator".into(),
            name: "intake".into(),
            parent_run_id: None,
            config_json: serde_json::json!({"thread_id": claim.intake_thread}).to_string(),
            messages_json: r#"[{"role":"user","content":[{"type":"text","text":"notice"}]}]"#
                .into(),
            checkpoints_json: "[]".into(),
            terminal_phase: "Checkpoint".into(),
            restorable: false,
            updated_at_ns: 1,
            host_inputs_json: "[]".into(),
        },
        expected_snapshot_revision: expected,
        binding: None,
        status: ProvenanceStatus::Verified {
            evidence: ProvenanceEvidence::CompletePositionMap,
        },
        map: ProvenanceMap {
            version: PROVENANCE_FORMAT_VERSION,
            raw_message_count: 1,
            checkpoint_count: 0,
            messages: vec![MessageProvenance {
                raw_index: 0,
                ordinal: 0,
                blocks: vec![BlockProvenance {
                    block_index: 0,
                    origin: BlockOrigin::GithubNotice {
                        notification_ids: claim
                            .notices
                            .iter()
                            .map(|notice| notice.notice_id.clone())
                            .collect(),
                    },
                    excluded_reason: Some(ExcludedReason::GeneratedBoundary),
                }],
            }],
        },
    }
}

fn conflict(result: Result<Option<SnapshotReceipt>, StorageError>) -> &'static str {
    match result {
        Err(StorageError::LaneDeliveryConflict(reason)) => reason,
        other => panic!("expected a conflict, got {other:?}"),
    }
}

// Given: a bound binding
// When: a round commits two new items
// Then: the notices, the cursor and the round token are stored together, and the same item
//       read again is not stored twice
#[test]
fn round_commit_inserts_notices_moves_cursor_and_token() {
    let f = Fixture::new();

    let first = f.round("a", items([1, 2]));

    assert_eq!(
        first.outcome,
        GithubRoundOutcome::Committed {
            round_seq: 1,
            inserted: 2
        }
    );
    assert!(first.diagnostics.is_empty());
    assert_eq!(f.numbers("a", "pending"), [1, 2]);
    assert_eq!(f.cursors("a"), [(REPO.into(), Some("c1".into()))]);
    assert_eq!(f.token("a"), (1, 0));
    let plan = f.plan("a");
    assert_eq!((plan.pending, plan.rotation), (2, 1));
    assert_eq!(plan.scans, [scan(REPO, Some("c1"))]);

    let again = f.round("a", items([2, 3]));
    assert_eq!(
        again.outcome,
        GithubRoundOutcome::Committed {
            round_seq: 2,
            inserted: 1
        }
    );
    assert_eq!(f.numbers("a", "pending"), [1, 2, 3]);
}

// Given: a round planned under one configuration revision
// When: the configuration moves on before the round commits
// Then: nothing is written
#[test]
fn round_commit_stale_after_revision_move_writes_nothing() {
    let f = Fixture::new();
    let planned = RoundCommit {
        notices: items([1]),
        ..f.commit("a")
    };
    f.observe(&[bound("a", &[REPO, "o/s"]), bound("b", &[REPO])]);

    let committed = f.handle().github_commit_round(planned).unwrap();

    assert_eq!(committed.outcome, GithubRoundOutcome::Stale);
    assert_eq!(f.numbers("a", "pending"), [0i64; 0]);
    assert!(f.cursors("a").is_empty());
    assert_eq!(f.count("SELECT count(*) FROM github_poll_state"), 0);
}

// Given: a deleted intake thread
// When: a round commits only baselines, only ignored items (cursors alone), or nothing
// Then: every shape is refused and no row is written
#[test]
fn round_fence_refuses_tombstoned_thread_for_every_round_shape() {
    let f = Fixture::new();
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) \
             VALUES ('thread-a','family',1)",
            [],
        )
        .unwrap();
    let baseline = RoundCommit {
        scans: vec![scan(REPO, None)],
        ..f.commit("a")
    };
    let ignored_only = f.commit("a");
    let no_room = RoundCommit {
        scans: Vec::new(),
        ..f.commit("a")
    };
    let other_thread = RoundCommit {
        intake_thread: "thread-a".into(),
        ..f.commit("b")
    };

    for shape in [baseline, ignored_only, no_room, other_thread] {
        let committed = f.handle().github_commit_round(shape).unwrap();
        assert_eq!(committed.outcome, GithubRoundOutcome::Stale);
    }
    assert_eq!(f.count("SELECT count(*) FROM github_scan_state"), 0);
    assert_eq!(f.count("SELECT count(*) FROM github_poll_state"), 0);
}

// Given: a committed cursor
// When: a notice of the next round cannot be stored
// Then: the whole round fails and the cursor and the token stay
#[test]
fn unverifiable_insert_fails_round_keeps_cursor() {
    let f = Fixture::new();
    f.round("a", Vec::new());
    let next = |notices| RoundCommit {
        scans: vec![scan(REPO, Some("c2"))],
        notices,
        ..f.commit("a")
    };

    for refused in [item(0, Some("alice")), item(1, Some("not a login"))] {
        let failed = f
            .handle()
            .github_commit_round(next(vec![item(5, None), refused]));
        assert!(failed.is_err());
    }
    f.sql()
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON github_notices WHEN NEW.number = 7 \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    assert!(f.handle().github_commit_round(next(items([6, 7]))).is_err());

    assert_eq!(f.cursors("a"), [(REPO.into(), Some("c1".into()))]);
    assert_eq!(f.token("a"), (1, 0));
    assert!(f.numbers("a", "pending").is_empty());
}

// Given: a full store
// When: a round brings one more item
// Then: the round fails rather than exceed the limit
#[test]
fn round_never_stores_more_than_the_pending_limit() {
    let f = Fixture::new();
    f.round("a", items(1..=100));

    let over = RoundCommit {
        notices: items([101]),
        ..f.commit("a")
    };

    assert!(f.handle().github_commit_round(over).is_err());
    assert_eq!(f.plan("a").pending, GITHUB_PENDING_MAX);
}

// Given: 25 pending notices
// When: they are claimed
// Then: the oldest 20 are taken with exactly one slot, and they stay pending
#[test]
fn claim_takes_at_most_twenty_in_seq_order_and_writes_one_slot() {
    let f = Fixture::new();
    f.round("a", items((1..=25).rev()));

    let claim = f.claimed(f.request("a"));

    assert_eq!(claimed_numbers(&claim), (6..=25).rev().collect::<Vec<_>>());
    assert_eq!(f.slots(), 1);
    assert_eq!(f.plan("a").pending, 25);
    assert_eq!(
        claim.notices[0].notice_id,
        github_notice_id(
            "a",
            claim.expect.generation,
            REPO,
            GithubItemKind::Issue,
            25
        )
    );
}

// Given: an adopted delivery of the current polling round
// When: another claim is made before the next round
// Then: the round is spent; after the next round the rest is claimed
#[test]
fn one_adoption_per_round() {
    let f = Fixture::new();
    f.round("a", items(1..=25));
    let first = f.claimed(f.request("a"));
    f.adopt(&first).unwrap().unwrap();

    assert_eq!(f.outcome(f.request("a")), GithubClaimOutcome::RoundSpent);
    assert_eq!(f.slots(), 1);
    assert_eq!(f.token("a"), (1, 1));

    f.round("a", Vec::new());
    let rest = f.claimed(f.request("a"));
    assert_eq!(claimed_numbers(&rest), [21, 22, 23, 24, 25]);
    f.adopt(&rest).unwrap().unwrap();
    assert_eq!(
        f.count("SELECT count(*) FROM host_input_receipts WHERE prompt_id LIKE 'github-notice:%'"),
        25
    );
}

// Given: six claims within one hour
// When: a seventh is made, before and after the oldest is an hour old
// Then: it waits until then; a lower configured budget applies as well
#[test]
fn seventh_claim_in_rolling_hour_waits_until_oldest_ages() {
    let f = Fixture::new();
    f.round("a", items([1]));
    let at = |now_ns, wakes_per_hour| ClaimRequest {
        now_ns,
        wakes_per_hour,
        ..f.request("a")
    };
    for claim in 0..6 {
        f.claimed(at(NOW + claim * MINUTE, 6));
    }

    assert_eq!(
        f.outcome(at(NOW + 10 * MINUTE, 6)),
        GithubClaimOutcome::WakeCap {
            next_free_at_ns: NOW + HOUR
        }
    );
    assert_eq!(
        f.outcome(at(NOW + 10 * MINUTE, 60)),
        GithubClaimOutcome::WakeCap {
            next_free_at_ns: NOW + HOUR
        }
    );
    assert_eq!(
        f.outcome(at(NOW + HOUR, 2)),
        GithubClaimOutcome::WakeCap {
            next_free_at_ns: NOW + HOUR + 4 * MINUTE
        }
    );
    assert_eq!(f.slots(), 6);
    f.claimed(at(NOW + HOUR, 6));
    // The other binding has its own budget.
    f.round("b", items([1]));
    f.claimed(f.request("b"));
}

// Given: a claim
// When: it is given up, or refused as stale at adoption
// Then: its slot stays used and the notices stay pending
#[test]
fn nack_or_stale_keeps_slot_and_pending_rows() {
    let f = Fixture::new();
    f.round("a", items([1]));
    let abandoned = f.claimed(f.request("a"));
    let claim = f.claimed(f.request("a"));
    assert_eq!(abandoned.notices, claim.notices);
    f.observe(&[bound("a", &[REPO, "o/s"]), bound("b", &[REPO])]);

    assert_eq!(conflict(f.adopt(&claim)), "stale_generation");

    assert_eq!(f.slots(), 2);
    assert_eq!(f.numbers("a", "pending"), [1]);
    assert_eq!(f.count("SELECT count(*) FROM host_input_receipts"), 0);
}

// Given: notices by listed, unlisted, unknown and `@me` authors and one of an unlisted
//        repository
// When: they are claimed with the viewer resolved
// Then: only the unlisted authors' are delivered and the others become obsolete
#[test]
fn claim_judges_ignore_blocked_unknown_and_at_me_by_given_login() {
    let f = Fixture::new();
    f.observe(&[bound("a", &[REPO, "o/s"]), bound("b", &[REPO])]);
    let mut other_repo = item(7, Some("alice"));
    other_repo.repo = "o/s".into();
    f.round(
        "a",
        vec![
            item(1, Some("alice")),
            item(2, Some("mallory")),
            item(3, Some("dependabot[bot]")),
            item(4, None),
            item(5, Some("Octo")),
            item(6, Some("renovate[bot]")),
            other_repo,
        ],
    );

    let claim = f.claimed(ClaimRequest {
        ignore: vec!["@me".into(), "Dependabot[bot]".into()],
        blocked: vec!["Mallory".into()],
        viewer_login: Some("octo".into()),
        ..f.request("a")
    });

    assert_eq!(claimed_numbers(&claim), [1, 6]);
    assert_eq!(f.numbers("a", "obsolete"), [2, 3, 4, 5, 7]);
}

// Given: a list naming `@me` and no resolved viewer
// When: a claim is made
// Then: it is held: no slot is used and no notice changes
#[test]
fn at_me_listed_without_login_holds_without_slot() {
    let f = Fixture::new();
    f.round("a", vec![item(1, Some("mallory"))]);

    let held = f.outcome(ClaimRequest {
        blocked: vec!["mallory".into(), "@me".into()],
        ..f.request("a")
    });

    assert_eq!(held, GithubClaimOutcome::Held);
    assert_eq!(f.slots(), 0);
    assert_eq!(f.numbers("a", "pending"), [1]);
}

// Given: a claim
// When: it is adopted by another run, after its notice changed, after its round was spent,
//       twice, or for a deleted thread
// Then: only the first matching adoption commits and a replay adds nothing
#[test]
fn adoption_rechecks_fence_round_and_pending_and_replays_nothing_twice() {
    let f = Fixture::new();
    f.round("a", items([1, 2]));
    let claim = f.claimed(f.request("a"));

    let other_run = GithubNoticeClaim {
        run_id: "run-other".into(),
        ..claim.clone()
    };
    assert_eq!(
        conflict(
            f.handle()
                .adopt_github_batch(other_run, write(None, &claim), NOW)
        ),
        "snapshot_destination_mismatch"
    );
    let mut renumbered = claim.clone();
    renumbered.notices[0].number = 9;
    assert_eq!(conflict(f.adopt(&renumbered)), "stale_notice");

    f.sql()
        .execute(
            "UPDATE github_poll_state SET delivered_round_seq = round_seq",
            [],
        )
        .unwrap();
    assert_eq!(conflict(f.adopt(&claim)), "round_spent");
    f.sql()
        .execute("UPDATE github_poll_state SET delivered_round_seq = 0", [])
        .unwrap();

    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(
        f.handle()
            .adopted_github_notice_ids(claim.notices.iter().map(|n| n.notice_id.clone()).collect())
            .unwrap()
            .len(),
        2
    );
    assert!(f.adopt(&claim).unwrap().is_none());
    assert_eq!(f.count("SELECT count(*) FROM host_input_receipts"), 2);

    f.round("a", items([3]));
    let late = f.claimed(f.request("a"));
    f.sql()
        .execute(
            "INSERT INTO thread_tombstones(thread_id,family_key,deleted_at_ns) \
             VALUES ('thread-a','family',1)",
            [],
        )
        .unwrap();
    assert_eq!(conflict(f.adopt(&late)), "stale_generation");
    assert!(
        !f.handle()
            .github_delivery_pending("thread-a".into())
            .unwrap()
    );
}

// Given: pending notices of two intake threads
// Then: both are destinations, page by page, until their notices are gone
#[test]
fn pending_destinations_list_threads_with_pending_notices() {
    let f = Fixture::new();
    f.round("a", items([1]));
    f.round("b", items([1]));
    let destinations = |after: &str| {
        f.handle()
            .pending_github_destinations(after.into())
            .unwrap()
    };

    assert_eq!(destinations(""), ["thread-a", "thread-b"]);
    assert_eq!(destinations("thread-a"), ["thread-b"]);
    assert!(
        f.handle()
            .github_delivery_pending("thread-a".into())
            .unwrap()
    );

    let claim = f.claimed(f.request("a"));
    f.adopt(&claim).unwrap().unwrap();
    assert_eq!(destinations(""), ["thread-b"]);
    assert!(
        !f.handle()
            .github_delivery_pending("thread-a".into())
            .unwrap()
    );
}

// Given: a claim of two notices, one of them already adopted
// Then: the batch is refused whole: no receipt is written and the other stays pending
#[test]
fn adoption_refuses_a_batch_adopted_only_in_part() {
    let f = Fixture::new();
    f.round("a", items([1, 2]));
    let claim = f.claimed(f.request("a"));
    f.sql()
        .execute(
            "UPDATE github_notices SET state = 'adopted', \
             receipt_prompt_id = 'github-notice:' || notice_id WHERE number = 1",
            [],
        )
        .unwrap();

    assert_eq!(conflict(f.adopt(&claim)), "stale_notice");
    assert_eq!(f.count("SELECT count(*) FROM host_input_receipts"), 0);
    assert_eq!(f.numbers("a", "pending"), [2]);
}

// Given: a destination that is not UTF-8 and sorts before a good one
// Then: the good destination is still listed
#[test]
fn unreadable_destination_does_not_hide_the_others() {
    let f = Fixture::new();
    f.round("a", items([1]));
    f.round("b", items([1]));
    f.damage(
        "UPDATE github_notices SET intake_thread = CAST(X'61FF' AS TEXT) WHERE binding_key = 'a'",
    );

    let destinations = f.handle().pending_github_destinations(String::new());
    assert_eq!(destinations.unwrap(), ["thread-b"]);
}

// Given: a claim judged under viewer epoch 1
// When: the epoch moved to 2 before the claim transaction
// Then: the claim is stale: no slot is used and no notice becomes obsolete, while damaged
//       slot rows are still repaired
#[test]
fn claim_fence_refuses_moved_viewer_epoch_without_obsolete_or_slot() {
    let f = Fixture::new();
    f.round("a", vec![item(1, Some("mallory"))]);
    f.slot("damaged", "'a'", "'later'");
    let epoch = Arc::new(AtomicU64::new(2));

    let claim = f.claim(ClaimRequest {
        blocked: vec!["mallory".into(), "@me".into()],
        viewer_login: Some("octo".into()),
        viewer_fence: Some(ViewerFence::new(Arc::clone(&epoch), 1)),
        ..f.request("a")
    });

    assert_eq!(claim.outcome, GithubClaimOutcome::Stale);
    assert_eq!(claim.diagnostics, [quarantined(Some("a"), 1)]);
    assert_eq!(f.slots(), 1);
    assert_eq!(f.numbers("a", "pending"), [1]);
}

// Given: a claim made at viewer epoch 1
// When: the epoch moves to 2 before adoption
// Then: the adoption is refused and no snapshot, receipt, notice state or token changes
#[test]
fn adoption_fence_refuses_moved_viewer_epoch() {
    let f = Fixture::new();
    f.round("a", items([1]));
    let epoch = Arc::new(AtomicU64::new(1));
    let claim = f.claimed(ClaimRequest {
        ignore: vec!["@me".into()],
        viewer_login: Some("octo".into()),
        viewer_fence: Some(ViewerFence::new(Arc::clone(&epoch), 1)),
        ..f.request("a")
    });
    epoch.store(2, Ordering::SeqCst);

    assert_eq!(conflict(f.adopt(&claim)), "stale_viewer");

    assert_eq!(f.count("SELECT count(*) FROM run_contexts"), 0);
    assert_eq!(f.count("SELECT count(*) FROM host_input_receipts"), 0);
    assert_eq!(f.numbers("a", "pending"), [1]);
    assert_eq!(f.token("a"), (1, 0));
}

// Given: notices and scan positions of a binding that claimed once
// When: its removal is observed and it is added again unchanged
// Then: they are gone, work started before stays stale and the used slot stays
#[test]
fn observed_removal_then_identical_readd_drops_notices_and_scan_rows() {
    let f = Fixture::new();
    f.round("a", items([1, 2]));
    f.round("b", items([1]));
    let claim = f.claimed(f.request("a"));
    let planned = f.commit("a");

    f.observe(&[bound("b", &[REPO])]);
    assert!(f.numbers("a", "pending").is_empty());
    assert!(f.cursors("a").is_empty());
    f.observe(&[bound("a", &[REPO]), bound("b", &[REPO])]);

    assert!(f.numbers("a", "pending").is_empty());
    assert_eq!(f.numbers("b", "pending"), [1]);
    assert_eq!(f.cursors("b").len(), 1);
    assert_eq!(f.slots(), 1);
    assert_eq!(
        f.handle().github_commit_round(planned).unwrap().outcome,
        GithubRoundOutcome::Stale
    );
    assert_eq!(conflict(f.adopt(&claim)), "stale_generation");
}

// Given: notices and scan positions of two repositories
// When: one repository is no longer listed
// Then: only its pending notices and positions are dropped, whatever the case it is written in
#[test]
fn repo_removal_drops_only_that_repo() {
    let f = Fixture::new();
    f.observe(&[bound("a", &[REPO, "o/s"])]);
    let mut other = item(2, Some("alice"));
    other.repo = "o/s".into();
    f.handle()
        .github_commit_round(RoundCommit {
            scans: vec![scan(REPO, Some("c1")), scan("o/s", Some("c2"))],
            notices: vec![item(1, Some("alice")), other],
            ..f.commit("a")
        })
        .unwrap();

    f.observe(&[bound("a", &["O/R"])]);

    assert_eq!(f.numbers("a", "pending"), [1]);
    assert_eq!(f.cursors("a"), [(REPO.into(), Some("c1".into()))]);
}

// Given: notices and scan positions of a binding
// When: its intake thread changes, or its row was damaged and is written anew
// Then: the new generation starts with none of them
#[test]
fn generation_change_drops_key_rows() {
    let f = Fixture::new();
    f.round("a", items([1]));
    let mut moved = bound("a", &[REPO]);
    moved.identity.as_mut().unwrap().intake_thread = Some("thread-new".into());
    f.observe(&[moved, bound("b", &[REPO])]);
    assert!(f.numbers("a", "pending").is_empty());
    assert!(f.cursors("a").is_empty());

    f.round("b", items([1]));
    f.damage("UPDATE github_binding_state SET generation = 'x' WHERE binding_key = 'b'");
    f.observe(&[bound("b", &[REPO])]);
    assert!(f.numbers("b", "pending").is_empty());
    assert!(f.cursors("b").is_empty());
}

// Given: notices and scan positions of a binding
// When: it is switched off, closed, or the bindings cannot be listed
// Then: everything is kept
#[test]
fn off_closed_and_unenumerable_keep_everything() {
    let f = Fixture::new();
    f.round("a", items([1]));
    let mut off = bound("a", &[REPO]);
    off.config_fp = "off".into();
    let closed = ObservedBinding {
        identity: None,
        repos: None,
        config_fp: "closed".into(),
        ..bound("a", &[])
    };

    for seen in [off, closed] {
        f.observe(&[seen, bound("b", &[REPO])]);
        assert_eq!(f.numbers("a", "pending"), [1]);
        assert_eq!(f.cursors("a").len(), 1);
    }
    f.observe_as(false, &[bound("b", &[REPO])]);
    assert_eq!(f.numbers("a", "pending"), [1]);
    assert_eq!(f.cursors("a").len(), 1);
}

// Given: five good slots and one of the same binding with an unreadable or future time
// When: a claim is made
// Then: the row counts from now, the budget is full and the damage is reported
#[test]
fn damaged_own_slot_repaired_counts_and_wakecap_still_reports() {
    for damaged in ["'yesterday'", "1.5", "0", "9223372036854775807"] {
        let f = Fixture::new();
        f.round("a", items([1]));
        for index in 0..5 {
            f.slot(&format!("s{index}"), "'a'", &NOW.to_string());
        }
        f.slot("damaged", "'a'", damaged);

        let claim = f.claim(f.request("a"));

        assert_eq!(
            claim.outcome,
            GithubClaimOutcome::WakeCap {
                next_free_at_ns: NOW + HOUR
            },
            "{damaged}"
        );
        assert_eq!(claim.diagnostics, [quarantined(Some("a"), 1)], "{damaged}");
        assert_eq!(f.slots(), 6);
        assert_eq!(
            f.count(&format!(
                "SELECT count(*) FROM github_wake_slots WHERE claimed_at_ns = {NOW}"
            )),
            6
        );
        assert!(f.claim(f.request("a")).diagnostics.is_empty());
    }
}

// Given: a damaged slot of `b`
// When: `a` claims
// Then: `a` is served and the diagnostic names `b`
#[test]
fn claim_of_a_reports_damaged_slot_of_b_as_b() {
    let f = Fixture::new();
    f.round("a", items([1]));
    f.slot("damaged", "'b'", "'x'");

    let claim = f.claim(f.request("a"));

    assert!(matches!(claim.outcome, GithubClaimOutcome::Claimed { .. }));
    assert_eq!(claim.diagnostics, [quarantined(Some("b"), 1)]);
}

// Given: six slots whose binding cannot be read
// When: `a` and `b` claim
// Then: they count for both
#[test]
fn unattributed_slot_counts_for_every_binding() {
    let f = Fixture::new();
    f.round("a", items([1]));
    f.round("b", items([1]));
    for index in 0..6 {
        f.slot(&format!("s{index}"), "x'61'", &NOW.to_string());
    }

    let first = f.claim(f.request("a"));
    let second = f.claim(f.request("b"));

    for claim in [&first, &second] {
        assert!(matches!(claim.outcome, GithubClaimOutcome::WakeCap { .. }));
    }
    assert_eq!(first.diagnostics, [quarantined(None, 6)]);
    assert!(second.diagnostics.is_empty());
    assert_eq!(f.slots(), 6);
}

// Given: a damaged slot row, a damaged pending row and an expectation that moved on
// When: a claim is made
// Then: only the slot row is repaired; no notice changes and no slot is added
#[test]
fn stale_claim_repairs_slots_but_writes_no_notice_or_slot() {
    let f = Fixture::new();
    f.round("a", items([1, 2]));
    let request = f.request("a");
    f.slot("damaged", "'a'", "'x'");
    f.damage("UPDATE github_notices SET kind = 'x' WHERE number = 1");
    f.observe(&[bound("a", &[REPO, "o/s"]), bound("b", &[REPO])]);

    let claim = f.claim(request);

    assert_eq!(claim.outcome, GithubClaimOutcome::Stale);
    assert_eq!(claim.diagnostics, [quarantined(Some("a"), 1)]);
    assert_eq!(f.numbers("a", "pending"), [1, 2]);
    assert_eq!(f.slots(), 1);
}

// Given: a poll state that does not decode
// When: a claim is made, then a round runs
// Then: the row is replaced as already delivered, and only the next round can be claimed
#[test]
fn damaged_poll_state_replaced_as_spent() {
    for damage in [
        "UPDATE github_poll_state SET delivered_round_seq = 'x' WHERE binding_key = 'a'",
        "UPDATE github_poll_state SET delivered_round_seq = 9 WHERE binding_key = 'a'",
        "UPDATE github_poll_state SET rotation = -1 WHERE binding_key = 'a'",
    ] {
        let f = Fixture::new();
        f.round("a", items([1]));
        f.damage(damage);

        let claim = f.claim(f.request("a"));

        assert_eq!(claim.outcome, GithubClaimOutcome::RoundSpent, "{damage}");
        assert_eq!(claim.diagnostics, [quarantined(Some("a"), 1)]);
        assert_eq!(f.slots(), 0);
        let (round, delivered) = f.token("a");
        assert_eq!(round, delivered);
        assert_eq!(f.plan("a").rotation, 0);
        f.round("a", Vec::new());
        f.claimed(f.request("a"));
    }
}

// Given: a scan position that does not decode
// When: a round is planned and committed
// Then: the target is no longer baselined, the row is removed and the gap is reported
#[test]
fn damaged_scan_row_rebaselines_with_diagnostic() {
    let f = Fixture::new();
    f.round("a", Vec::new());
    f.damage("UPDATE github_scan_state SET cursor = 'a b' WHERE binding_key = 'a'");
    assert!(f.plan("a").scans.is_empty());

    let committed = f
        .handle()
        .github_commit_round(RoundCommit {
            scans: Vec::new(),
            ..f.commit("a")
        })
        .unwrap();

    assert_eq!(
        committed.diagnostics,
        [diagnostic(
            GithubRowDiagnostic::SYNC_INCOMPLETE,
            Some("a"),
            1
        )]
    );
    assert!(f.cursors("a").is_empty());
}

// Given: one undecodable pending row among others
// When: they are claimed
// Then: it is removed and reported, and the others are delivered
#[test]
fn damaged_notice_deleted_batch_continues() {
    let f = Fixture::new();
    f.round("a", items([1, 2, 3]));
    f.damage("UPDATE github_notices SET number = 'two' WHERE number = 2");

    let claim = f.claim(f.request("a"));

    assert_eq!(claim.diagnostics, [quarantined(Some("a"), 1)]);
    let GithubClaimOutcome::Claimed { notices, .. } = claim.outcome else {
        panic!("{:?}", claim.outcome);
    };
    assert_eq!(notices.iter().map(|n| n.number).collect::<Vec<_>>(), [1, 3]);
    assert_eq!(f.count("SELECT count(*) FROM github_notices"), 2);
}

// Given: a damaged stored row under the ID of an item read again
// When: a round stores the item
// Then: the damaged row is replaced
#[test]
fn damaged_row_under_a_new_notice_id_is_replaced() {
    let f = Fixture::new();
    f.round("a", items([1]));
    f.damage("UPDATE github_notices SET generation = 'x'");

    let committed = f.round("a", items([1]));

    assert_eq!(committed.diagnostics, [quarantined(Some("a"), 1)]);
    assert_eq!(f.numbers("a", "pending"), [1]);
    assert!(f.claim(f.request("a")).diagnostics.is_empty());
}

// Given: a damaged poll state, scan position, notice and binding row of `a`
// When: `b` polls, claims and adopts
// Then: `b` is not affected
#[test]
fn damaged_rows_of_a_do_not_block_b() {
    let f = Fixture::new();
    f.round("a", items([1]));
    f.damage("UPDATE github_poll_state SET round_seq = 'x' WHERE binding_key = 'a'");
    f.damage("UPDATE github_scan_state SET cursor = 'a b' WHERE binding_key = 'a'");
    f.damage("UPDATE github_notices SET generation = 'x' WHERE binding_key = 'a'");
    f.damage("UPDATE github_binding_state SET generation = 'x' WHERE binding_key = 'a'");

    f.round("b", items([1]));
    let claim = f.claim(f.request("b"));
    assert!(claim.diagnostics.is_empty());
    let GithubClaimOutcome::Claimed {
        round_seq, notices, ..
    } = claim.outcome
    else {
        panic!("{:?}", claim.outcome);
    };
    f.adopt(&GithubNoticeClaim {
        expect: f.expect("b"),
        intake_thread: thread("b"),
        run_id: run("b"),
        round_seq,
        viewer_fence: None,
        notices,
        inbox: Vec::new(),
    })
    .unwrap()
    .unwrap();
}

// Given: a damaged adopted row of `a` that carries the receipt ID `b` needs next
// When: `b` polls, claims and adopts
// Then: `b` commits its receipt and adopted state
#[test]
fn damaged_receipt_of_a_does_not_block_b_adoption() {
    let f = Fixture::new();
    let next = github_notice_id(
        "b",
        f.expect("b").generation,
        REPO,
        GithubItemKind::Issue,
        1,
    );
    f.damage(&format!(
        "INSERT INTO github_notices(notice_id,binding_key,intake_thread,generation,repo,kind,\
         number,state,receipt_prompt_id,state_at_ns) VALUES ('gnot-a','a','thread-a',1,'o/r',\
         'issue',1,'adopted','github-notice:{next}',1)"
    ));

    f.round("b", items([1]));
    let claim = f.claimed(f.request("b"));
    f.adopt(&claim).unwrap().unwrap();

    assert_eq!(f.numbers("b", "adopted"), [1]);
    assert_eq!(
        f.count(&format!(
            "SELECT count(*) FROM host_input_receipts WHERE prompt_id = 'github-notice:{next}'"
        )),
        1
    );
}

// Given: a store full of pending rows whose generation is not a number
// When: a claim is made, with an unspent or a spent round token
// Then: they are removed and reported and the next round has the whole room again
#[test]
fn corrupt_generation_pending_rows_quarantined_and_room_returns() {
    for spent in [false, true] {
        let f = Fixture::new();
        f.round("a", items(1..=100));
        f.damage("UPDATE github_notices SET generation = 'x'");
        if spent {
            f.damage("UPDATE github_poll_state SET delivered_round_seq = round_seq");
        }
        assert_eq!(f.plan("a").pending, GITHUB_PENDING_MAX);

        let claim = f.claim(f.request("a"));

        let expected = if spent {
            GithubClaimOutcome::RoundSpent
        } else {
            GithubClaimOutcome::Empty
        };
        assert_eq!(claim.outcome, expected);
        assert_eq!(claim.diagnostics, [quarantined(Some("a"), 100)]);
        assert_eq!(f.slots(), 0);
        assert_eq!(f.plan("a").pending, 0);
    }
}

// Given: unreadable and good pending rows mixed, and a good one of another generation
// When: they are claimed and adopted
// Then: the unreadable rows are removed, the good rows of this generation are delivered in
//       order and the other generation's becomes obsolete
#[test]
fn corrupt_and_valid_pending_rows_mixed_valid_delivered() {
    let f = Fixture::new();
    f.round("a", items(1..=7));
    f.damage("UPDATE github_notices SET generation = 'x' WHERE number IN (1,3,5)");
    // A row of another generation carries that generation's ID.
    let later = f.expect("a").generation + 1;
    let id = github_notice_id("a", later, REPO, GithubItemKind::Issue, 4);
    f.damage(&format!(
        "UPDATE github_notices SET generation = {later}, notice_id = '{id}' WHERE number = 4"
    ));

    let claim = f.claim(f.request("a"));

    assert_eq!(claim.diagnostics, [quarantined(Some("a"), 3)]);
    let GithubClaimOutcome::Claimed {
        round_seq, notices, ..
    } = claim.outcome
    else {
        panic!("{:?}", claim.outcome);
    };
    assert_eq!(
        notices.iter().map(|n| n.number).collect::<Vec<_>>(),
        [2, 6, 7]
    );
    assert_eq!(f.numbers("a", "obsolete"), [4]);
    f.adopt(&GithubNoticeClaim {
        expect: f.expect("a"),
        intake_thread: thread("a"),
        run_id: run("a"),
        round_seq,
        viewer_fence: None,
        notices,
        inbox: Vec::new(),
    })
    .unwrap()
    .unwrap();
    assert_eq!(f.numbers("a", "adopted"), [2, 6, 7]);
}

// Given: pending rows whose ID is empty, blank or another binding's, beside good ones
// When: they are claimed and adopted
// Then: those rows are removed and reported and the good rows are adopted
#[test]
fn pending_rows_with_a_wrong_id_are_quarantined_and_the_others_adopted() {
    let f = Fixture::new();
    f.round("a", items(1..=5));
    let foreign = github_notice_id(
        "b",
        f.expect("b").generation,
        REPO,
        GithubItemKind::Issue,
        3,
    );
    for (number, id) in [(1, ""), (2, "   "), (3, foreign.as_str())] {
        f.damage(&format!(
            "UPDATE github_notices SET notice_id = '{id}' WHERE number = {number}"
        ));
    }

    let GithubClaimTx {
        outcome,
        diagnostics,
    } = f.claim(f.request("a"));

    assert_eq!(diagnostics, [quarantined(Some("a"), 3)]);
    let GithubClaimOutcome::Claimed {
        round_seq, notices, ..
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    f.adopt(&GithubNoticeClaim {
        expect: f.expect("a"),
        intake_thread: thread("a"),
        run_id: run("a"),
        round_seq,
        viewer_fence: None,
        notices,
        inbox: Vec::new(),
    })
    .unwrap()
    .unwrap();
    assert_eq!(f.numbers("a", "adopted"), [4, 5]);
    assert_eq!(f.count("SELECT count(*) FROM github_notices"), 2);
}

// Given: a slot insert that fails
// When: a claim is made
// Then: the whole claim is rolled back: no slot is used and no notice changes
#[test]
fn failed_claim_txn_consumes_no_slot() {
    let f = Fixture::new();
    f.round("a", vec![item(1, Some("mallory")), item(2, Some("alice"))]);
    f.sql()
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE INSERT ON github_wake_slots \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    let failed = f.handle().github_claim_notices(ClaimRequest {
        blocked: vec!["mallory".into()],
        ..f.request("a")
    });

    assert!(failed.is_err());
    assert_eq!(f.slots(), 0);
    assert_eq!(f.numbers("a", "pending"), [1, 2]);
}

// Given: an adopted, an obsolete and a pending notice
// When: a round runs more than a day later
// Then: only the pending one is kept
#[test]
fn adopted_and_obsolete_pruned_after_a_day() {
    let f = Fixture::new();
    f.round("a", vec![item(1, Some("alice")), item(2, Some("mallory"))]);
    let claim = f.claimed(ClaimRequest {
        blocked: vec!["mallory".into()],
        ..f.request("a")
    });
    f.adopt(&claim).unwrap().unwrap();
    f.round("a", items([3]));
    assert_eq!(f.count("SELECT count(*) FROM github_notices"), 3);

    f.handle()
        .github_commit_round(RoundCommit {
            now_ns: NOW + 25 * HOUR,
            ..f.commit("a")
        })
        .unwrap();

    assert_eq!(f.count("SELECT count(*) FROM github_notices"), 1);
    assert_eq!(f.numbers("a", "pending"), [3]);
}
