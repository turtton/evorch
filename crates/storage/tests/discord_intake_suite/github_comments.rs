//! The GitHub comment ledger: the permit, the shared hourly cap, the single slot, the rule
//! against a resend and damaged rows. Every time is given explicitly.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use storage::StorageError;
use storage::github_comment::*;
use storage::github_notice::{GithubItemKind, GithubRowDiagnostic, ViewerFence};
use storage::thread_retention::ReclaimBudget;

use crate::github_candidates::{Fixture, REPO, thread};

const HOUR_MS: i64 = 3_600_000;
const NOW_MS: i64 = 1_000 * HOUR_MS;
const CORE: &str = "gcore-1";
const OTHER_CORE: &str = "gcore-2";

use CommentState::{NotSent, Posted, Sending, Unknown};
use PermitOutcome::{Busy, CapReached, Damaged, Duplicate, NotCurrent, Permitted};

fn attempt_id(attempt: u32) -> String {
    format!("gcom-{attempt:032x}")
}

fn digest(body: u32) -> String {
    format!("{body:064x}")
}

impl Fixture {
    /// Attempt `attempt` of binding `key` to post body `body` on issue `number`.
    fn request(&self, key: &str, attempt: u32, number: u32, body: u32) -> CommentPermit {
        CommentPermit {
            attempt_id: attempt_id(attempt),
            core_epoch: CORE.into(),
            expect: self.expect(key),
            viewer_fence: None,
            target: CommentTarget {
                repo: REPO.into(),
                kind: GithubItemKind::Issue,
                number,
            },
            body_sha256: digest(body),
            cap: GITHUB_COMMENT_MAX_PER_HOUR,
            now_ms: NOW_MS,
        }
    }

    fn permit(&self, request: CommentPermit) -> PermitTx {
        self.handle().permit_github_comment(request).unwrap()
    }

    fn outcome(&self, request: CommentPermit) -> PermitOutcome {
        self.permit(request).outcome
    }

    fn settle(&self, attempt: u32, result: CommentResult) -> Result<(), StorageError> {
        self.handle()
            .settle_github_comment(attempt_id(attempt), CORE.into(), result, NOW_MS)
    }

    /// A permitted and settled attempt.
    fn sent(&self, key: &str, attempt: u32, number: u32, body: u32, result: CommentResult) {
        assert_eq!(
            self.outcome(self.request(key, attempt, number, body)),
            Permitted
        );
        self.settle(attempt, result).unwrap();
    }

    fn comments(&self) -> Vec<CommentAttempt> {
        self.handle().github_comment_attempts().unwrap()
    }

    fn states(&self) -> Vec<CommentState> {
        self.comments()
            .into_iter()
            .map(|row| row.state.expect("a readable state"))
            .collect()
    }

    /// Writes `value` (an SQL expression) into one column of one attempt.
    fn corrupt(&self, attempt: u32, column: &str, value: &str) {
        let changed = self
            .sql()
            .execute(
                &format!(
                    "UPDATE github_comment_attempts SET {column} = {value} WHERE attempt_id = ?1"
                ),
                [attempt_id(attempt)],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
}

fn repaired(rows: usize) -> Vec<GithubRowDiagnostic> {
    vec![GithubRowDiagnostic {
        code: GithubRowDiagnostic::COMMENT_ROW_REPAIRED,
        binding: None,
        rows,
    }]
}

fn at(mut request: CommentPermit, now_ms: i64) -> CommentPermit {
    request.now_ms = now_ms;
    request
}

fn capped(mut request: CommentPermit, cap: u32) -> CommentPermit {
    request.cap = cap;
    request
}

fn of_core(mut request: CommentPermit, core: &str) -> CommentPermit {
    request.core_epoch = core.into();
    request
}

// Given: an empty ledger
// When: an attempt is permitted and settled in each way
// Then: it is recorded as sending with its stamp and every settled state fills the window
#[test]
fn permit_inserts_sending_and_every_state_counts_in_window() {
    let f = Fixture::new();

    let tx = f.permit(f.request("a", 1, 7, 1));

    assert_eq!(tx.outcome, Permitted);
    assert_eq!(tx.diagnostics, []);
    let rows = f.comments();
    assert_eq!(
        rows,
        [CommentAttempt {
            attempt_id: Some(attempt_id(1)),
            binding_key: Some("a".into()),
            target: Some(f.request("a", 1, 7, 1).target),
            body_sha256: Some(digest(1)),
            state: Some(Sending),
            core_epoch: Some(CORE.into()),
            started_at: Some(NOW_MS),
            settled_at: None,
        }]
    );
    let stamp: (u64, u64) = f
        .sql()
        .query_row(
            "SELECT generation, config_revision FROM github_comment_attempts",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let expect = f.expect("a");
    assert_eq!(stamp, (expect.generation, expect.config_revision));
    f.settle(1, CommentResult::Posted).unwrap();
    f.sent("a", 2, 8, 2, CommentResult::NotSent);
    f.sent("a", 3, 9, 3, CommentResult::Unknown);
    assert_eq!(f.states(), [Posted, NotSent, Unknown]);
    assert_eq!(f.comments()[0].settled_at, Some(NOW_MS));
    assert_eq!(
        f.outcome(capped(f.request("a", 4, 10, 4), 3)),
        CapReached,
        "posted, not_sent and unknown all count"
    );
}

// Given: five attempts of two bindings in every state, the last one sending for another core
// Then: no binding gets a sixth until the window has passed, whatever cap it asks for
#[test]
fn cap_counts_all_bindings_and_states() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.sent("b", 2, 2, 2, CommentResult::NotSent);
    f.sent("a", 3, 3, 3, CommentResult::Unknown);
    f.sent("b", 4, 4, 4, CommentResult::Unknown);
    assert_eq!(
        f.outcome(of_core(f.request("a", 5, 5, 5), OTHER_CORE)),
        Permitted
    );

    assert_eq!(f.outcome(f.request("b", 6, 6, 6)), CapReached);
    assert_eq!(f.outcome(capped(f.request("b", 7, 7, 7), 255)), CapReached);

    assert_eq!(f.states(), [Posted, NotSent, Unknown, Unknown, Unknown]);
    assert_eq!(
        f.outcome(at(f.request("b", 8, 8, 8), NOW_MS + HOUR_MS - 1)),
        CapReached
    );
    assert_eq!(
        f.outcome(at(f.request("b", 9, 9, 9), NOW_MS + HOUR_MS)),
        Permitted
    );
}

// Given: two attempts half an hour apart under a cap of two
// Then: each leaves the window an hour after it started, not at a shared boundary
#[test]
fn window_rolls_per_attempt() {
    let f = Fixture::new();
    let half = HOUR_MS / 2;
    let attempt = |number: u32, now_ms: i64| {
        f.outcome(capped(
            at(f.request("a", number, number, number), now_ms),
            2,
        ))
    };
    let post = |number: u32, now_ms: i64| {
        assert_eq!(attempt(number, now_ms), Permitted);
        f.settle(number, CommentResult::Posted).unwrap();
    };
    post(1, NOW_MS);
    post(2, NOW_MS + half);
    assert_eq!(attempt(3, NOW_MS + HOUR_MS - 1), CapReached);

    post(4, NOW_MS + HOUR_MS);

    assert_eq!(attempt(5, NOW_MS + HOUR_MS + half - 1), CapReached);
    post(6, NOW_MS + HOUR_MS + half);
}

// Given: one row with an unreadable state and an unreadable time
// Then: the repair reports one row
#[test]
fn a_row_damaged_twice_is_repaired_once() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "state", "NULL");
    f.corrupt(1, "started_at", "NULL");

    let tx = f.permit(f.request("a", 2, 2, 2));

    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.states(), [Unknown, Sending]);
    assert_eq!(f.comments()[0].started_at, Some(NOW_MS));
}

#[test]
fn cap_zero_refuses() {
    let f = Fixture::new();

    assert_eq!(f.outcome(capped(f.request("a", 1, 1, 1), 0)), CapReached);

    assert_eq!(f.comments(), []);
}

#[test]
fn lowered_cap_counts_existing_rows() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.sent("a", 2, 2, 2, CommentResult::Posted);

    assert_eq!(f.outcome(capped(f.request("a", 3, 3, 3), 2)), CapReached);
    assert_eq!(f.outcome(capped(f.request("a", 4, 4, 4), 3)), Permitted);
}

#[test]
fn one_in_flight_globally() {
    let f = Fixture::new();
    assert_eq!(f.outcome(f.request("a", 1, 1, 1)), Permitted);

    assert_eq!(f.outcome(f.request("b", 2, 2, 2)), Busy);

    assert_eq!(f.states(), [Sending]);
    f.settle(1, CommentResult::Posted).unwrap();
    assert_eq!(f.outcome(f.request("b", 3, 2, 2)), Permitted);
}

// Given: a sending attempt another core left behind
// Then: the next permit makes it unknown, takes the slot and forbids a resend of that pair
#[test]
fn orphan_sending_becomes_unknown_and_frees_slot() {
    let f = Fixture::new();
    assert_eq!(
        f.outcome(of_core(f.request("a", 1, 1, 1), OTHER_CORE)),
        Permitted
    );

    let tx = f.permit(f.request("a", 2, 2, 2));

    assert_eq!(tx.outcome, Permitted);
    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.states(), [Unknown, Sending]);
    assert_eq!(f.comments()[0].settled_at, Some(NOW_MS));
    f.settle(2, CommentResult::Posted).unwrap();
    assert_eq!(f.outcome(f.request("b", 3, 1, 1)), Duplicate);
}

#[test]
fn orphan_sweep_counts() {
    let f = Fixture::new();
    assert_eq!(f.outcome(f.request("a", 1, 1, 1)), Permitted);
    let sweep = |core: &str| {
        f.handle()
            .settle_orphaned_github_comments(core.into(), NOW_MS + 5)
            .unwrap()
    };

    assert_eq!(sweep(CORE), 0, "its own attempt is still in flight");
    assert_eq!(sweep(OTHER_CORE), 1);
    assert_eq!(sweep(OTHER_CORE), 0);

    assert_eq!(f.states(), [Unknown]);
    assert_eq!(f.comments()[0].settled_at, Some(NOW_MS + 5));
}

// Given: an attempt of unknown outcome
// Then: the same body on the same item is refused for every binding at any later time, and
//       another body, item or kind is not
#[test]
fn unknown_forbids_same_target_and_body_forever_across_bindings() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Unknown);
    let year = NOW_MS + 365 * 24 * HOUR_MS;

    assert_eq!(f.outcome(f.request("b", 2, 1, 1)), Duplicate);
    assert_eq!(f.outcome(at(f.request("b", 3, 1, 1), year)), Duplicate);

    let mut other_repo = at(f.request("b", 7, 1, 1), year);
    other_repo.target.repo = "o/other".into();
    assert_eq!(f.outcome(other_repo), Permitted);
    f.settle(7, CommentResult::Posted).unwrap();

    let mut other_kind = at(f.request("b", 4, 1, 1), year);
    other_kind.target.kind = GithubItemKind::PullRequest;
    assert_eq!(f.outcome(other_kind), Permitted);
    f.settle(4, CommentResult::Posted).unwrap();
    assert_eq!(f.outcome(at(f.request("b", 5, 1, 2), year)), Permitted);
    f.settle(5, CommentResult::Posted).unwrap();
    assert_eq!(f.outcome(at(f.request("b", 6, 2, 1), year)), Permitted);
}

#[test]
fn posted_or_not_sent_does_not_forbid_resend() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.sent("a", 2, 2, 2, CommentResult::NotSent);

    assert_eq!(f.outcome(f.request("b", 3, 1, 1)), Permitted);
    f.settle(3, CommentResult::Posted).unwrap();
    assert_eq!(f.outcome(f.request("b", 4, 2, 2)), Permitted);
}

// Given: an orphaned attempt and a binding whose configuration moved since the lookup
// Then: the permit is refused without a row and the repair is still committed
#[test]
fn stale_expect_refuses_without_row_but_commits_repairs() {
    let f = Fixture::new();
    assert_eq!(
        f.outcome(of_core(f.request("a", 1, 1, 1), OTHER_CORE)),
        Permitted
    );
    let mut stale = f.request("a", 2, 2, 2);
    stale.expect.config_revision += 1;

    let tx = f.permit(stale);

    assert_eq!(tx.outcome, NotCurrent);
    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.states(), [Unknown]);
}

#[test]
fn moved_viewer_epoch_refuses_without_row() {
    let f = Fixture::new();
    assert_eq!(
        f.outcome(of_core(f.request("a", 1, 1, 1), OTHER_CORE)),
        Permitted
    );
    let epoch = Arc::new(AtomicU64::new(2));
    let mut moved = f.request("a", 2, 2, 2);
    moved.viewer_fence = Some(ViewerFence::new(epoch.clone(), 1));

    let tx = f.permit(moved);

    assert_eq!(tx.outcome, NotCurrent);
    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.states(), [Unknown]);
    let mut held = f.request("a", 3, 2, 2);
    held.viewer_fence = Some(ViewerFence::new(epoch, 2));
    assert_eq!(f.outcome(held), Permitted);
}

#[test]
fn settle_only_own_sending() {
    let f = Fixture::new();
    assert_eq!(f.outcome(f.request("a", 1, 1, 1)), Permitted);
    let refused = Err(StorageError::LaneDeliveryConflict("attempt_not_sending"));

    let foreign = f.handle().settle_github_comment(
        attempt_id(1),
        OTHER_CORE.into(),
        CommentResult::Posted,
        NOW_MS,
    );
    assert_eq!(foreign, refused);
    assert_eq!(f.settle(9, CommentResult::Posted), refused);
    assert_eq!(f.states(), [Sending]);

    f.settle(1, CommentResult::Unknown).unwrap();
    assert_eq!(f.settle(1, CommentResult::Posted), refused);
    assert_eq!(f.states(), [Unknown]);
}

#[test]
fn abandon_sets_not_sent() {
    let f = Fixture::new();
    assert_eq!(f.outcome(f.request("a", 1, 1, 1)), Permitted);

    f.handle()
        .abandon_github_comment(attempt_id(1), CORE.into(), NOW_MS + 1)
        .unwrap();

    assert_eq!(f.states(), [NotSent]);
    assert_eq!(f.comments()[0].settled_at, Some(NOW_MS + 1));
}

// Given: settled, unknown and unreadable rows
// Then: a day later only the readable posted and not_sent rows are gone
#[test]
fn prune_after_a_day_keeps_unknown_and_undecodable() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.sent("a", 2, 2, 2, CommentResult::NotSent);
    f.sent("a", 3, 3, 3, CommentResult::Unknown);
    f.sent("a", 4, 4, 4, CommentResult::Posted);
    f.corrupt(4, "body_sha256", "'short'");
    let day = NOW_MS + GITHUB_COMMENT_PRUNE_AFTER_MS;
    let attempts = |f: &Fixture| {
        f.comments()
            .into_iter()
            .map(|row| row.attempt_id.unwrap())
            .collect::<Vec<_>>()
    };

    assert_eq!(f.outcome(at(f.request("a", 5, 5, 5), day)), Permitted);
    assert_eq!(attempts(&f).len(), 5, "not older than a day yet");
    f.settle(5, CommentResult::Unknown).unwrap();
    assert_eq!(f.outcome(at(f.request("a", 6, 6, 6), day + 1)), Permitted);

    assert_eq!(attempts(&f), [3, 4, 5, 6].map(attempt_id));
}

#[test]
fn damaged_time_repaired_counts_one_hour() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "started_at", "NULL");
    let later = NOW_MS + 10 * HOUR_MS;

    let tx = f.permit(at(f.request("a", 2, 2, 2), later));

    assert_eq!(tx.outcome, Permitted);
    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.comments()[0].started_at, Some(later));
    f.settle(2, CommentResult::Posted).unwrap();
    assert_eq!(
        f.outcome(capped(at(f.request("a", 3, 3, 3), later), 2)),
        CapReached,
        "the repaired row uses a slot"
    );
    assert_eq!(
        f.outcome(capped(at(f.request("a", 4, 4, 4), later + HOUR_MS), 2)),
        Permitted
    );
}

#[test]
fn future_time_repaired_to_now() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "started_at", &(NOW_MS + 100 * HOUR_MS).to_string());

    let tx = f.permit(f.request("a", 2, 2, 2));

    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.comments()[0].started_at, Some(NOW_MS));
}

#[test]
fn damaged_state_becomes_unknown_and_forbids_pair() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "state", "x'00'");

    let tx = f.permit(f.request("b", 2, 1, 1));

    assert_eq!(tx.outcome, Duplicate);
    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.states(), [Unknown]);
    assert_eq!(f.outcome(f.request("b", 3, 1, 2)), Permitted);
}

#[test]
fn damaged_hash_blocks_only_that_target() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "body_sha256", "NULL");

    assert_eq!(f.outcome(f.request("b", 2, 1, 2)), Damaged(Scope::Target));

    assert_eq!(f.outcome(f.request("b", 3, 2, 1)), Permitted);
}

#[test]
fn damaged_target_blocks_only_that_body() {
    for (column, value) in [
        ("repo", "'O/R'"),
        ("repo", "'o_o/r'"),
        ("repo", "x'00'"),
        ("kind", "'commit'"),
        ("number", "0"),
        ("number", "'one'"),
    ] {
        let f = Fixture::new();
        f.sent("a", 1, 1, 1, CommentResult::Posted);
        f.corrupt(1, column, value);

        assert_eq!(
            f.outcome(f.request("b", 2, 2, 1)),
            Damaged(Scope::Body),
            "{column} = {value}"
        );

        assert_eq!(
            f.outcome(f.request("b", 3, 1, 2)),
            Permitted,
            "{column} = {value}"
        );
    }
}

// Given: a row that names neither its target nor its body
// Then: every comment of every binding stops, however old the row is, until a person fixes it
#[test]
fn undecodable_row_stops_all_until_fixed() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "repo", "NULL");
    f.corrupt(1, "body_sha256", "NULL");
    let later = NOW_MS + 48 * HOUR_MS;

    assert_eq!(f.outcome(f.request("b", 2, 2, 2)), Damaged(Scope::All));
    assert_eq!(
        f.outcome(at(f.request("a", 3, 3, 3), later)),
        Damaged(Scope::All)
    );
    assert_eq!(f.comments().len(), 1, "the evidence is kept");

    f.corrupt(1, "repo", "'o/r'");
    f.corrupt(1, "body_sha256", &format!("'{}'", digest(1)));
    assert_eq!(f.outcome(at(f.request("a", 4, 4, 4), later)), Permitted);
}

#[test]
fn damaged_rows_count_toward_global_cap() {
    let f = Fixture::new();
    for attempt in 1..=5 {
        f.sent("a", attempt, attempt, attempt, CommentResult::Posted);
    }
    f.corrupt(1, "repo", "NULL");
    f.corrupt(2, "kind", "NULL");
    f.corrupt(3, "body_sha256", "NULL");
    f.corrupt(4, "state", "NULL");
    f.corrupt(5, "started_at", "'yesterday'");

    assert_eq!(f.outcome(f.request("b", 6, 6, 6)), CapReached);
}

#[test]
fn cap_one_damaged_time_refused_then_allowed_after_an_hour() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Posted);
    f.corrupt(1, "started_at", "'x'");
    let later = NOW_MS + 10 * HOUR_MS;

    let tx = f.permit(capped(at(f.request("a", 2, 2, 2), later), 1));

    assert_eq!(tx.outcome, CapReached);
    assert_eq!(tx.diagnostics, repaired(1));
    assert_eq!(f.comments()[0].started_at, Some(later));
    assert_eq!(
        f.outcome(capped(at(f.request("a", 3, 3, 3), later + HOUR_MS), 1)),
        Permitted
    );
}

// Given: an orphaned attempt and a database that refuses the new row
// Then: the permit fails and not even its repair is kept
#[test]
fn failed_permit_txn_writes_nothing() {
    let f = Fixture::new();
    assert_eq!(
        f.outcome(of_core(f.request("a", 1, 1, 1), OTHER_CORE)),
        Permitted
    );
    f.sql()
        .execute_batch(
            "CREATE TRIGGER refuse_comment BEFORE INSERT ON github_comment_attempts \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    assert!(
        f.handle()
            .permit_github_comment(f.request("a", 2, 2, 2))
            .is_err()
    );

    assert_eq!(f.states(), [Sending]);
    f.sql()
        .execute_batch("DROP TRIGGER refuse_comment;")
        .unwrap();
    assert_eq!(f.outcome(f.request("a", 3, 2, 2)), Permitted);
}

#[test]
fn permit_refuses_values_it_cannot_read_back() {
    let f = Fixture::new();
    let valid = f.request("a", 1, 1, 1);
    let breaks: [fn(&mut CommentPermit); 7] = [
        |p| p.attempt_id = "gcom-1".into(),
        |p| p.core_epoch.clear(),
        |p| p.target.repo = "O/r".into(),
        |p| p.target.repo = "o/r/x".into(),
        |p| p.target.number = 0,
        |p| p.body_sha256 = "AB".repeat(32),
        |p| p.now_ms = -1,
    ];

    for broken in breaks {
        let mut request = valid.clone();
        broken(&mut request);
        assert!(f.handle().permit_github_comment(request).is_err());
    }

    assert_eq!(f.comments(), []);
}

// Given: attempts of a binding whose intake thread is deleted and reclaimed
// Then: the ledger keeps them, so neither the budget nor the resend rule is reset
#[test]
fn thread_reclaim_keeps_comment_ledger() {
    let f = Fixture::new();
    f.sent("a", 1, 1, 1, CommentResult::Unknown);
    let intake = thread("a");
    f.tombstone(&intake);
    f.sql()
        .execute(
            "INSERT INTO reclaim_jobs(family_key,state,created_at_ns,updated_at_ns) \
             VALUES ('family','db_pending',1,1)",
            [],
        )
        .unwrap();

    loop {
        let progress = f.handle().reclaim_step(ReclaimBudget::default()).unwrap();
        assert_eq!(progress.last_error, None);
        if progress.jobs_db_pending == 0 {
            break;
        }
    }

    assert_eq!(f.states(), [Unknown]);
    assert_eq!(f.outcome(f.request("b", 2, 1, 1)), Duplicate);
}
