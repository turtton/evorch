use rusqlite::{StatementStatus, params};

use super::*;

fn db() -> Database {
    Database::open_in_memory().unwrap()
}

/// An index row in `state`; blocks are visible only when `indexed` at the
/// current revision.
fn run_row(db: &Database, run: &str, state: &str, source: u64, indexed: Option<u64>) {
    let blocked = (state == "blocked").then_some("provenance_unknown");
    let evicted = (state == "evicted").then_some("logical_budget");
    let retry = (state == "retry_wait").then_some(10_i64);
    let present = state != "deleted";
    db.conn
        .execute(
            "INSERT INTO thread_index_runs(run_id, state, source_revision, snapshot_revision, \
             indexed_revision, source_context_sha256, extractor_version, accounting_version, \
             source_updated_at_ns, retention_at_ns, blocked_reason, evicted_reason, \
             next_attempt_at_ns, source_present, indexed_extractor_version) \
             VALUES (?1, ?2, ?3, 7, ?4, 'hash', ?9, 0, 1, 1, ?5, ?6, ?7, ?8, ?9)",
            params![
                run,
                state,
                source,
                indexed,
                blocked,
                evicted,
                retry,
                present,
                crate::thread_index::EXTRACTOR_VERSION
            ],
        )
        .unwrap();
}

fn indexed(db: &Database, run: &str) {
    run_row(db, run, "indexed", 3, Some(3));
}

fn block(db: &Database, run: &str, ordinal: usize, kind: &str, text: &str) -> i64 {
    let role = if ordinal.is_multiple_of(2) {
        "user"
    } else {
        "assistant"
    };
    db.conn
        .query_row(
            "INSERT INTO conversation_blocks(run_id, source_kind, source_key, ordinal, \
             block_index, role, kind, tool_name, truncated, hash, text) \
             VALUES (?1, 'message', ?2, ?3, 0, ?4, ?5, ?6, 0, 'h', ?7) RETURNING id",
            params![
                run,
                format!("{ordinal}:0"),
                ordinal,
                role,
                kind,
                (kind != "text").then_some("shell"),
                text
            ],
            |row| row.get(0),
        )
        .unwrap()
}

/// Independent oracle for the scan stream: one plain statement per authorized
/// run, with none of the keyset or UNION ALL machinery under test.
fn all_candidates(
    db: &Database,
    runs: &[String],
    kinds: &[IndexBlockKind],
) -> Vec<ConversationCandidate> {
    let kind_list = kinds
        .iter()
        .map(|kind| format!("'{}'", kind_text(*kind)))
        .collect::<Vec<_>>()
        .join(", ");
    let mut all = Vec::new();
    for (seq, run) in runs.iter().enumerate() {
        let sql = format!(
            "SELECT b.id, ?2, b.run_id, r.source_revision, r.snapshot_revision, \
                    b.source_kind, b.ordinal, b.block_index, b.note_seq, b.role, b.kind, \
                    b.tool_name, b.truncated, b.text \
             FROM conversation_blocks b JOIN thread_index_runs r ON r.run_id = b.run_id \
             WHERE b.run_id = ?1 AND ({}) AND b.kind IN ({kind_list}) \
               AND b.run_id NOT IN (SELECT run_id FROM run_tombstones) \
             ORDER BY b.id",
            current_index_sql()
        );
        let mut statement = db.conn.prepare(&sql).unwrap();
        let rows = statement
            .query_map(params![run, to_i64(seq)], candidate)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        all.extend(rows);
    }
    all
}

fn texts(db: &Database, runs: &[&str], kinds: &[IndexBlockKind]) -> Vec<String> {
    let runs = names(runs);
    all_candidates(db, &runs, kinds)
        .into_iter()
        .map(|candidate| candidate.text)
        .collect()
}

const TEXT: &[IndexBlockKind] = &[IndexBlockKind::Text];

#[test]
fn scan_and_coverage_require_the_current_extractor() {
    let db = db();
    indexed(&db, "run-current");
    indexed(&db, "run-obsolete");
    indexed(&db, "run-mismatched");
    for run in ["run-current", "run-obsolete", "run-mismatched"] {
        block(&db, run, 0, "text", "oldneedle ab");
    }
    db.conn.execute("UPDATE thread_index_runs SET extractor_version = 0, indexed_extractor_version = 0 WHERE run_id = 'run-obsolete'", []).unwrap();
    db.conn.execute("UPDATE thread_index_runs SET indexed_extractor_version = 0 WHERE run_id = 'run-mismatched'", []).unwrap();
    let runs = ["run-current", "run-obsolete", "run-mismatched"];
    let scanned = chunk(
        &db,
        &names(&runs),
        TEXT,
        None,
        limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
    );
    let scanned: Vec<_> = scanned.blocks.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(scanned, ["oldneedle ab"]);
    let coverage = db.thread_index_coverage(&runs.map(str::to_owned)).unwrap();
    assert_eq!(
        coverage.iter().map(|r| r.coverage).collect::<Vec<_>>(),
        [
            RunCoverage::Indexed,
            RunCoverage::Pending,
            RunCoverage::Pending
        ]
    );
}

#[test]
fn only_current_indexed_runs_in_the_batch_are_scanned_in_the_callers_order() {
    let db = db();
    indexed(&db, "run-a");
    indexed(&db, "run-b");
    run_row(&db, "run-stale", "indexed", 4, Some(3));
    run_row(&db, "run-pending", "pending", 4, Some(3));
    let mut ids = Vec::new();
    for run in ["run-a", "run-b", "run-stale", "run-pending", "run-other"] {
        for ordinal in 0..3 {
            ids.push((
                run,
                block(&db, run, ordinal, "text", &format!("needle {run}")),
            ));
        }
    }
    // The caller's order (b before a) is the scan order.
    let runs = names(&["run-b", "run-a", "run-stale", "run-pending"]);
    let (all, _) = drain(
        &db,
        &runs,
        TEXT,
        limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
    );
    let order: Vec<(String, i64)> = all
        .iter()
        .map(|candidate| (candidate.run_id.clone(), candidate.position.block_id))
        .collect();
    let expected: Vec<(String, i64)> = ids
        .iter()
        .filter(|(run, _)| *run == "run-b")
        .chain(ids.iter().filter(|(run, _)| *run == "run-a"))
        .map(|(run, id)| ((*run).to_owned(), *id))
        .collect();
    assert_eq!(order, expected);
    assert!(all.iter().all(|candidate| candidate.source_revision == 3
        && candidate.snapshot_revision == 7
        && !candidate.truncated));
    // Keyset pages concatenate to the full result.
    let (paged, _) = drain(&db, &runs, TEXT, limits(2, NO_BYTE_LIMIT));
    assert_eq!(paged, all);
}

#[test]
fn runs_outside_the_batch_never_change_rows_or_positions() {
    let db = db();
    indexed(&db, "run-visible");
    block(&db, "run-visible", 0, "text", "shared needle");
    let runs = vec!["run-visible".to_owned()];
    let before = chunk(&db, &runs, TEXT, None, limits(10, NO_BYTE_LIMIT));
    for index in 0..300 {
        let run = format!("run-hidden-{index}");
        indexed(&db, &run);
        block(&db, &run, 0, "text", "shared needle");
    }
    assert_eq!(
        chunk(&db, &runs, TEXT, None, limits(10, NO_BYTE_LIMIT)),
        before
    );
    assert_eq!(
        db.thread_index_coverage(&runs).unwrap()[0].coverage,
        RunCoverage::Indexed
    );
}

#[test]
fn compound_boundary_deduplicates_kinds_but_preserves_run_sequences() {
    let db = db();
    indexed(&db, "run");
    for (ordinal, kind) in ["text", "tool_use", "tool_result", "tool_error"]
        .iter()
        .enumerate()
    {
        block(&db, "run", ordinal, kind, "needle");
    }
    let runs = vec!["run".to_owned(); MAX_SEARCH_BATCH_RUNS];
    let kinds = [
        IndexBlockKind::Text,
        IndexBlockKind::WorkingNote,
        IndexBlockKind::ToolUse,
        IndexBlockKind::ToolResult,
        IndexBlockKind::ToolError,
        IndexBlockKind::Text,
        IndexBlockKind::ToolResult,
    ];
    let scan = ConversationScan {
        runs: &runs,
        kinds: &kinds,
        after: None,
    };
    let (sql, _) = conversation_scan_sql(&scan, MAX_SEARCH_PAGE_ROWS);
    assert_eq!(sql.matches(" UNION ALL ").count(), 499);
    let expected = all_candidates(&db, &runs, &kinds);
    assert_eq!(expected.len(), 4 * MAX_SEARCH_BATCH_RUNS);
    for max_blocks in [1, 200, MAX_SEARCH_PAGE_ROWS] {
        let (rows, _) = drain(&db, &runs, &kinds, limits(max_blocks, NO_BYTE_LIMIT));
        assert_eq!(rows, expected, "{max_blocks}");
    }
}

#[test]
fn tool_results_include_errors_only_when_requested() {
    let db = db();
    indexed(&db, "run-1");
    block(&db, "run-1", 0, "text", "needle text");
    block(&db, "run-1", 1, "tool_use", "needle call");
    block(&db, "run-1", 2, "tool_result", "needle ok");
    block(&db, "run-1", 3, "tool_error", "needle failed");
    let scanned = |kinds: &[IndexBlockKind]| {
        let runs = names(&["run-1"]);
        let (rows, _) = drain(
            &db,
            &runs,
            kinds,
            limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
        );
        rows.into_iter().map(|row| row.text).collect::<Vec<_>>()
    };
    assert_eq!(scanned(TEXT), ["needle text"]);
    assert_eq!(
        scanned(&[IndexBlockKind::ToolResult, IndexBlockKind::ToolError]),
        ["needle ok", "needle failed"]
    );
    assert_eq!(texts(&db, &["run-1"], TEXT), ["needle text"]);
}

#[test]
fn coverage_classifies_every_state_and_missing_rows() {
    let db = db();
    indexed(&db, "run-i");
    run_row(&db, "run-old", "indexed", 5, Some(4));
    run_row(&db, "run-p", "pending", 1, None);
    run_row(&db, "run-r", "retry_wait", 1, None);
    run_row(&db, "run-b", "blocked", 1, None);
    run_row(&db, "run-e", "evicted", 1, None);
    run_row(&db, "run-d", "deleted", 1, None);
    let runs: Vec<String> = [
        "run-i", "run-old", "run-p", "run-r", "run-b", "run-e", "run-d", "run-none",
    ]
    .map(String::from)
    .to_vec();
    let coverage = db.thread_index_coverage(&runs).unwrap();
    let kinds: Vec<RunCoverage> = coverage.iter().map(|run| run.coverage).collect();
    assert_eq!(
        kinds,
        [
            RunCoverage::Indexed,
            RunCoverage::Pending,
            RunCoverage::Pending,
            RunCoverage::RetryWait,
            RunCoverage::Blocked,
            RunCoverage::Evicted,
            RunCoverage::Deleted,
            RunCoverage::Undiscovered
        ]
    );
    assert_eq!(coverage[0].source_revision, Some(3));
    assert_eq!(coverage[7].source_revision, None);
    let mut summary = IndexCoverageSummary::default();
    kinds.iter().for_each(|kind| summary.add(*kind));
    assert_eq!(
        (
            summary.indexed,
            summary.pending,
            summary.evicted,
            summary.missing
        ),
        (1, 4, 1, 2)
    );
    assert_eq!(summary.unindexed(), 7);
    assert!(summary.backfill_in_progress());
    let mut settled = IndexCoverageSummary::default();
    [
        RunCoverage::Indexed,
        RunCoverage::Blocked,
        RunCoverage::Evicted,
        RunCoverage::Deleted,
    ]
    .into_iter()
    .for_each(|kind| settled.add(kind));
    assert!(!settled.backfill_in_progress());
}

#[test]
fn coverage_batches_are_bounded_and_nonempty() {
    let db = db();
    let too_many: Vec<String> = (0..=MAX_SEARCH_BATCH_RUNS)
        .map(|index| format!("run-{index}"))
        .collect();
    for runs in [&too_many[..], &[]] {
        assert!(db.thread_index_coverage(runs).is_err());
    }
    assert_eq!(
        db.thread_index_coverage(&too_many[..MAX_SEARCH_BATCH_RUNS])
            .unwrap()
            .len(),
        MAX_SEARCH_BATCH_RUNS
    );
}

// ---- Bounded keyset scan (`conversation_scan_chunk`) ----

const ALL_KINDS: &[IndexBlockKind] = &[
    IndexBlockKind::Text,
    IndexBlockKind::ToolUse,
    IndexBlockKind::ToolResult,
    IndexBlockKind::ToolError,
];
const KIND_NAMES: [&str; 4] = ["text", "tool_use", "tool_result", "tool_error"];
const NO_BYTE_LIMIT: usize = usize::MAX;

fn names(runs: &[&str]) -> Vec<String> {
    runs.iter().map(|run| (*run).to_owned()).collect()
}

fn limits(max_blocks: usize, max_bytes: usize) -> ScanLimits {
    ScanLimits {
        max_blocks,
        max_bytes,
    }
}

fn chunk(
    db: &Database,
    runs: &[String],
    kinds: &[IndexBlockKind],
    after: Option<CandidatePosition>,
    limits: ScanLimits,
) -> ScanChunk {
    db.conversation_scan_chunk(&ConversationScan { runs, kinds, after }, limits)
        .unwrap()
}

/// Drain a scan chunk by chunk, checking each chunk's stop contract. Returns
/// the blocks and the number of chunks. Ends on the `exhausted` signal only.
fn drain(
    db: &Database,
    runs: &[String],
    kinds: &[IndexBlockKind],
    limits: ScanLimits,
) -> (Vec<ConversationCandidate>, usize) {
    let mut blocks = Vec::new();
    let mut after = None;
    let mut chunks = 0;
    loop {
        let next = chunk(db, runs, kinds, after, limits);
        chunks += 1;
        assert!(next.blocks.len() <= limits.max_blocks);
        assert_eq!(
            next.scanned_bytes,
            next.blocks.iter().map(|b| b.text.len()).sum::<usize>()
        );
        if next.exhausted {
            // Ran out of rows strictly before either limit was reached.
            assert!(next.blocks.len() < limits.max_blocks, "{limits:?}");
            assert!(next.scanned_bytes < limits.max_bytes, "{limits:?}");
        } else {
            // Stopped at a limit, and only on the row that reached it.
            let last = next.blocks.last().unwrap();
            let before = next.scanned_bytes - last.text.len();
            assert!(
                next.blocks.len() == limits.max_blocks || next.scanned_bytes >= limits.max_bytes,
                "{limits:?}"
            );
            assert!(before < limits.max_bytes, "{limits:?}");
        }
        after = next.blocks.last().map(|b| b.position).or(after);
        blocks.extend(next.blocks);
        if next.exhausted {
            return (blocks, chunks);
        }
    }
}

/// Runs with the four kinds interleaved by id, text of varying length.
fn interleaved_fixture(db: &Database, runs: &[&str], per_run: usize) {
    for run in runs {
        indexed(db, run);
    }
    for ordinal in 0..per_run {
        for (index, run) in runs.iter().enumerate() {
            let kind = KIND_NAMES[(ordinal + index) % KIND_NAMES.len()];
            let text = "x".repeat(1 + (ordinal * 7 + index * 3) % 23);
            block(db, run, ordinal, kind, &text);
        }
    }
}

#[test]
fn scan_chunks_drain_to_exactly_the_oracle_stream_in_order() {
    let db = db();
    let names_ = ["r0", "r1", "r2", "r3"];
    interleaved_fixture(&db, &names_, 60);
    // A duplicate run keeps its own seq, and an interleaved hidden run must
    // not appear.
    indexed(&db, "hidden");
    block(&db, "hidden", 0, "text", "hidden");
    let runs = names(&["r2", "r0", "r3", "r2", "r1"]);
    let expected = all_candidates(&db, &runs, ALL_KINDS);
    assert_eq!(expected.len(), 5 * 60);
    let total: usize = expected.iter().map(|b| b.text.len()).sum();
    for (max_blocks, max_bytes) in [
        (1, NO_BYTE_LIMIT),
        (7, NO_BYTE_LIMIT),
        (MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
        (MAX_SEARCH_PAGE_ROWS, 1),
        (MAX_SEARCH_PAGE_ROWS, 40),
        (MAX_SEARCH_PAGE_ROWS, total),
        (13, 100),
        (3, 1_000),
    ] {
        let (blocks, chunks) = drain(&db, &runs, ALL_KINDS, limits(max_blocks, max_bytes));
        assert_eq!(blocks, expected, "{max_blocks} {max_bytes}");
        assert!(chunks >= 1);
        if max_blocks == 1 {
            // One block per chunk plus the closing empty exhausted chunk.
            assert_eq!(chunks, expected.len() + 1);
        }
    }
    // Each kind subset is the same stream restricted to those kinds.
    let kinds = [IndexBlockKind::ToolError, IndexBlockKind::Text];
    let (subset, _) = drain(&db, &runs, &kinds, limits(11, NO_BYTE_LIMIT));
    assert_eq!(subset, all_candidates(&db, &runs, &kinds));
    assert!(subset.iter().all(|b| kinds.contains(&b.kind)));
}

#[test]
fn scan_stops_on_block_count_or_byte_threshold_and_reports_exhaustion() {
    let db = db();
    indexed(&db, "run");
    for ordinal in 0..4 {
        block(&db, "run", ordinal, "text", &"y".repeat(10));
    }
    let runs = names(&["run"]);
    let first =
        |max_blocks, max_bytes| chunk(&db, &runs, TEXT, None, limits(max_blocks, max_bytes));

    // Count limit: stops at the row, even though nothing else remains.
    let by_count = first(4, NO_BYTE_LIMIT);
    assert_eq!((by_count.blocks.len(), by_count.scanned_bytes), (4, 40));
    assert!(!by_count.exhausted);
    let tail = chunk(
        &db,
        &runs,
        TEXT,
        by_count.blocks.last().map(|b| b.position),
        limits(4, NO_BYTE_LIMIT),
    );
    assert!(tail.blocks.is_empty() && tail.exhausted && tail.scanned_bytes == 0);

    // More room than rows: exhausted in the same call.
    let all = first(5, NO_BYTE_LIMIT);
    assert_eq!((all.blocks.len(), all.exhausted), (4, true));

    // Byte limit reached exactly, then crossed by the final included row.
    let exact = first(MAX_SEARCH_PAGE_ROWS, 20);
    assert_eq!((exact.blocks.len(), exact.scanned_bytes), (2, 20));
    assert!(!exact.exhausted);
    let crossing = first(MAX_SEARCH_PAGE_ROWS, 25);
    assert_eq!((crossing.blocks.len(), crossing.scanned_bytes), (3, 30));
    assert!(!crossing.exhausted);
    let minimal = first(MAX_SEARCH_PAGE_ROWS, 1);
    assert_eq!((minimal.blocks.len(), minimal.scanned_bytes), (1, 10));
    // Total just below the threshold is consumed and exhausted.
    let under = first(MAX_SEARCH_PAGE_ROWS, 41);
    assert_eq!(
        (under.blocks.len(), under.scanned_bytes, under.exhausted),
        (4, 40, true)
    );
    // Reaching the threshold with the very last row does not claim exhaustion.
    let last_row = first(MAX_SEARCH_PAGE_ROWS, 40);
    assert_eq!((last_row.blocks.len(), last_row.exhausted), (4, false));

    // Resuming after an early stop continues without repeating a row.
    let rest = chunk(
        &db,
        &runs,
        TEXT,
        crossing.blocks.last().map(|b| b.position),
        limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
    );
    assert_eq!((rest.blocks.len(), rest.exhausted), (1, true));
    assert_eq!(
        rest.blocks[0].position.block_id,
        all.blocks[3].position.block_id
    );
}

#[test]
fn scan_rejects_invalid_batches_limits_and_kinds() {
    let db = db();
    indexed(&db, "run");
    let one = names(&["run"]);
    let too_many: Vec<String> = (0..=MAX_SEARCH_BATCH_RUNS)
        .map(|i| format!("run-{i}"))
        .collect();
    let scan = |runs: &[String], kinds: &[IndexBlockKind], limits| {
        db.conversation_scan_chunk(
            &ConversationScan {
                runs,
                kinds,
                after: None,
            },
            limits,
        )
    };
    assert!(scan(&one, TEXT, limits(1, 1)).is_ok());
    assert!(scan(&one, TEXT, limits(MAX_SEARCH_PAGE_ROWS, usize::MAX)).is_ok());
    assert!(scan(&[], TEXT, limits(1, 1)).is_err());
    assert!(scan(&too_many, TEXT, limits(1, 1)).is_err());
    assert!(scan(&too_many[..MAX_SEARCH_BATCH_RUNS], TEXT, limits(1, 1)).is_ok());
    assert!(scan(&one, &[], limits(1, 1)).is_err());
    assert!(scan(&one, TEXT, limits(0, 1)).is_err());
    assert!(scan(&one, TEXT, limits(MAX_SEARCH_PAGE_ROWS + 1, 1)).is_err());
    assert!(scan(&one, TEXT, limits(1, 0)).is_err());
}

#[test]
fn scan_batch_boundary_duplicate_runs_kinds_and_cursor_extremes() {
    let db = db();
    // Exactly the largest batch, one block each.
    let runs: Vec<String> = (0..MAX_SEARCH_BATCH_RUNS)
        .map(|i| format!("run-{i}"))
        .collect();
    let mut ids = Vec::new();
    for run in &runs {
        indexed(&db, run);
        ids.push(block(&db, run, 0, "text", "t"));
        block(&db, run, 1, "tool_result", "r");
    }
    let (blocks, _) = drain(
        &db,
        &runs,
        ALL_KINDS,
        limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
    );
    assert_eq!(blocks.len(), 2 * MAX_SEARCH_BATCH_RUNS);
    assert_eq!(blocks, all_candidates(&db, &runs, ALL_KINDS));
    let (small, _) = drain(&db, &runs, ALL_KINDS, limits(9, NO_BYTE_LIMIT));
    assert_eq!(small, blocks);
    for (seq, pair) in blocks.chunks(2).enumerate() {
        assert_eq!(
            pair[0].position,
            CandidatePosition {
                seq,
                block_id: ids[seq]
            }
        );
        assert_eq!(pair[1].position.seq, seq);
    }

    // The same run repeated: separate seqs. Repeated kinds: no repeated rows.
    let repeated = vec!["run-0".to_owned(); 3];
    let (rows, _) = drain(
        &db,
        &repeated,
        &[IndexBlockKind::Text, IndexBlockKind::Text],
        limits(2, NO_BYTE_LIMIT),
    );
    let positions: Vec<_> = rows.iter().map(|b| b.position).collect();
    let expected: Vec<_> = (0..3)
        .map(|seq| CandidatePosition {
            seq,
            block_id: ids[0],
        })
        .collect();
    assert_eq!(positions, expected);

    // Cursor beyond the batch, at usize::MAX, or past every id of its seq.
    let done = |after| chunk(&db, &repeated, TEXT, Some(after), limits(5, 5));
    for seq in [repeated.len(), usize::MAX] {
        let past = done(CandidatePosition { seq, block_id: 0 });
        assert!(past.blocks.is_empty() && past.exhausted && past.scanned_bytes == 0);
    }
    let last = done(CandidatePosition {
        seq: 2,
        block_id: i64::MAX,
    });
    assert!(last.blocks.is_empty() && last.exhausted);
    let skip_first = done(CandidatePosition {
        seq: 0,
        block_id: i64::MAX,
    });
    let seqs: Vec<_> = skip_first.blocks.iter().map(|b| b.position.seq).collect();
    assert_eq!(seqs, [1, 2]);
    // A negative id sorts before every row of its seq.
    let before_all = done(CandidatePosition {
        seq: 0,
        block_id: i64::MIN,
    });
    assert_eq!(before_all.blocks.len(), 3);
}

#[test]
fn scan_returns_nothing_for_noncurrent_or_unknown_runs() {
    let db = db();
    run_row(&db, "stale", "indexed", 4, Some(3));
    run_row(&db, "pending", "pending", 3, Some(3));
    run_row(&db, "deleted", "deleted", 3, Some(3));
    run_row(&db, "retry", "retry_wait", 3, Some(3));
    run_row(&db, "blocked", "blocked", 3, Some(3));
    run_row(&db, "evicted", "evicted", 3, Some(3));
    indexed(&db, "current");
    for run in [
        "stale", "pending", "deleted", "retry", "blocked", "evicted", "current", "orphan",
    ] {
        block(&db, run, 0, "text", "body");
    }
    let hidden = names(&[
        "stale", "pending", "deleted", "retry", "blocked", "evicted", "missing", "orphan",
    ]);
    let empty = chunk(
        &db,
        &hidden,
        ALL_KINDS,
        None,
        limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT),
    );
    assert!(empty.blocks.is_empty() && empty.exhausted && empty.scanned_bytes == 0);
    let mixed = [&hidden[..3], &["current".to_owned()], &hidden[3..]].concat();
    let (rows, _) = drain(&db, &mixed, ALL_KINDS, limits(1, NO_BYTE_LIMIT));
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].run_id.as_str(), rows[0].position.seq),
        ("current", 3)
    );
}

#[test]
fn scan_statement_is_finalized_so_a_writer_can_checkpoint() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let cfg = crate::StorageConfig {
        db_path: dir.path().join("scan.db"),
        ..Default::default()
    };
    let db = Database::open(&cfg).unwrap();
    let writer = Database::open(&cfg).unwrap();
    writer.conn.busy_timeout(Duration::ZERO).unwrap();
    assert_eq!(db.pragma_string("journal_mode").unwrap(), "wal");
    indexed(&db, "run");
    for ordinal in 0..20 {
        block(&db, "run", ordinal, "text", "body");
    }
    let runs = names(&["run"]);
    let truncate = |writer: &Database| -> i64 {
        // Move the WAL forward so the checkpoint has work to wait on.
        writer
            .conn
            .execute(
                "UPDATE thread_index_runs SET snapshot_revision = snapshot_revision + 1",
                [],
            )
            .unwrap();
        writer
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .unwrap()
    };
    // Control: a statement stepped once and left alive pins the snapshot.
    {
        let scan = ConversationScan {
            runs: &runs,
            kinds: TEXT,
            after: None,
        };
        let (sql, params) = conversation_scan_sql(&scan, 20);
        let mut statement = db.conn.prepare(&sql).unwrap();
        let mut rows = statement.query(params_from_iter(params)).unwrap();
        assert!(rows.next().unwrap().is_some());
        assert_eq!(truncate(&writer), 1, "a live statement must block TRUNCATE");
    }
    for max_blocks in [1, 5, 20, 21] {
        // Early stop, count stop and exhaustion all release the snapshot.
        let next = chunk(&db, &runs, TEXT, None, limits(max_blocks, NO_BYTE_LIMIT));
        assert!(!next.blocks.is_empty());
        assert_eq!(truncate(&writer), 0, "max_blocks={max_blocks}");
    }
    let by_bytes = chunk(&db, &runs, TEXT, None, limits(MAX_SEARCH_PAGE_ROWS, 9));
    assert!(!by_bytes.exhausted);
    assert_eq!(truncate(&writer), 0);
}

fn scan_plan(db: &Database, scan: &ConversationScan<'_>, limit: usize) -> (String, Vec<String>) {
    let (sql, params) = conversation_scan_sql(scan, limit);
    let plan = db
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .unwrap()
        .query_map(params_from_iter(params), |row| row.get(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    (sql, plan)
}

/// `(chunk, VmStep, Sort, FullscanStep)` of one production call.
fn measured_scan(
    db: &Database,
    scan: &ConversationScan<'_>,
    limits: ScanLimits,
) -> (ScanChunk, i32, i32, i32) {
    let mut status = (0, 0, 0);
    let result = db
        .scan_chunk_observed(scan, limits, &mut |statement| {
            status = (
                statement.get_status(StatementStatus::VmStep),
                statement.get_status(StatementStatus::Sort),
                statement.get_status(StatementStatus::FullscanStep),
            );
        })
        .unwrap();
    (result, status.0, status.1, status.2)
}

#[test]
fn scan_plan_is_scope_first_ordered_and_sorts_nothing() {
    let db = db();
    for count in [1, 4, MAX_SEARCH_BATCH_RUNS] {
        let runs: Vec<_> = (0..count).map(|i| format!("run-{i}")).collect();
        for after in [
            None,
            Some(CandidatePosition {
                seq: 0,
                block_id: 5,
            }),
        ] {
            let scan = ConversationScan {
                runs: &runs,
                kinds: ALL_KINDS,
                after,
            };
            let (sql, plan) = scan_plan(&db, &scan, MAX_SEARCH_PAGE_ROWS);
            assert!(!sql.contains("conversation_fts"));
            let position = |text: &str| {
                plan.iter()
                    .position(|step| step.contains(text))
                    .unwrap_or_else(|| panic!("missing {text}: {plan:#?}"))
            };
            assert!(
                position("SEARCH r USING INDEX sqlite_autoindex_thread_index_runs_1")
                    < position("SEARCH b USING INDEX idx_conversation_blocks_kind")
            );
            assert!(
                plan.iter().all(|step| {
                    !step.contains("conversation_fts")
                        && !step.contains("TEMP B-TREE")
                        && !step.starts_with("SCAN b")
                }),
                "{plan:#?}"
            );
            assert!(plan.iter().any(|step| step == "MERGE (UNION ALL)"));
        }
    }
    // Runtime counters of a real call: no sorter, no full table scan.
    let runs = names(&["a", "b"]);
    for run in &runs {
        indexed(&db, run);
        for ordinal in 0..30 {
            block(&db, run, ordinal, KIND_NAMES[ordinal % 4], "payload");
        }
    }
    let scan = ConversationScan {
        runs: &runs,
        kinds: ALL_KINDS,
        after: None,
    };
    let (result, _, sort, fullscan) =
        measured_scan(&db, &scan, limits(MAX_SEARCH_PAGE_ROWS, NO_BYTE_LIMIT));
    assert_eq!(result.blocks.len(), 60);
    assert_eq!((sort, fullscan), (0, 0));
}

fn vm_fixture(db: &Database) -> Vec<String> {
    let runs: Vec<_> = (0..8).map(|i| format!("run-{i}")).collect();
    for run in &runs {
        indexed(db, run);
        for ordinal in 0..10 {
            block(db, run, ordinal, "text", "scan payload % _ \\ Ä");
            block(db, run, ordinal + 10, "tool_result", "scan payload");
        }
    }
    runs
}

#[test]
fn scan_vm_work_is_linear_in_rows_and_arms() {
    let db = db();
    let runs = vm_fixture(&db);
    let kinds = [IndexBlockKind::Text, IndexBlockKind::ToolResult];
    let arms = i32::try_from(runs.len() * kinds.len()).unwrap();
    let scan = ConversationScan {
        runs: &runs,
        kinds: &kinds,
        after: None,
    };
    let measured: Vec<_> = [1, 10, 40, 160]
        .into_iter()
        .map(|max_blocks| {
            let (result, vm, _, _) = measured_scan(&db, &scan, limits(max_blocks, NO_BYTE_LIMIT));
            let rows = i32::try_from(result.blocks.len()).unwrap();
            eprintln!("scan rows={rows} arms={arms} VM={vm}");
            (rows, vm)
        })
        .collect();
    for (rows, vm) in measured {
        assert!(
            vm <= VM_PER_ROW * rows + VM_PER_ARM * arms,
            "rows={rows} VM={vm}"
        );
    }
}

/// Measured on the bundled SQLite for `vm_fixture` (16 arms): 985 VM steps for
/// 1 row, 1471 for 10, 2994 for 40 and 8780 for 160, i.e. about 49 steps per
/// row and 58 per arm (nine of them the arm's tombstone probe). The bounds keep
/// ~10% headroom over that fit.
const VM_PER_ROW: i32 = 60;
const VM_PER_ARM: i32 = 66;

#[test]
fn scan_vm_work_ignores_invisible_and_noncurrent_blocks() {
    let db = db();
    let visible = vm_fixture(&db);
    run_row(&db, "run-stale", "indexed", 4, Some(3));
    run_row(&db, "run-pending", "pending", 3, Some(3));
    run_row(&db, "run-deleted", "deleted", 3, Some(3));
    let mut scope = names(&["run-stale", "run-pending", "run-deleted", "run-missing"]);
    scope.extend(visible.iter().rev().cloned());
    let kinds = [IndexBlockKind::Text, IndexBlockKind::ToolResult];
    let scans: Vec<_> = [&visible[..1], &scope[..4], &scope[..]]
        .into_iter()
        .flat_map(|runs| {
            [1, 7, MAX_SEARCH_PAGE_ROWS]
                .into_iter()
                .flat_map(move |max_blocks| {
                    [
                        None,
                        Some(CandidatePosition {
                            seq: 0,
                            block_id: 1,
                        }),
                    ]
                    .into_iter()
                    .map(move |after| (runs, after, max_blocks))
                })
        })
        .collect();
    let measure = |db: &Database| -> Vec<_> {
        scans
            .iter()
            .map(|(runs, after, max_blocks)| {
                let scan = ConversationScan {
                    runs,
                    kinds: &kinds,
                    after: *after,
                };
                let (result, vm, sort, fullscan) =
                    measured_scan(db, &scan, limits(*max_blocks, NO_BYTE_LIMIT));
                assert_eq!((sort, fullscan), (0, 0));
                (result, vm)
            })
            .collect()
    };
    let before = measure(&db);
    let tx = db.conn.unchecked_transaction().unwrap();
    for i in 0..256 {
        let run = format!("run-hidden-{i}");
        indexed(&db, &run);
        for target in [run.as_str(), "run-stale", "run-pending", "run-deleted"] {
            for ordinal in 0..8 {
                block(
                    &db,
                    target,
                    1000 + i * 8 + ordinal,
                    "text",
                    "scan payload % _ \\ Ä",
                );
            }
        }
    }
    tx.commit().unwrap();
    for (scan, (before, after)) in scans.iter().zip(before.iter().zip(measure(&db))) {
        assert_eq!(before.0, after.0, "{scan:?}");
        assert_eq!(before.1, after.1, "VM steps changed: {scan:?}");
    }
}
