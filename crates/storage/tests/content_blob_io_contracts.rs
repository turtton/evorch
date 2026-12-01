//! IO contracts of the content blob collector and schema: what one maintenance tick
//! reads and writes is bounded by constants, not by how large the database is.
//!
//! Every figure here is a count (WAL frames, SQLite VM steps), never a duration.

use std::ffi::{c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::{Connection, ffi};
use storage::{Database, Storage, StorageConfig};

static VM_STEPS: AtomicU64 = AtomicU64::new(0);

// SQLite invokes PROFILE while the statement pointer is valid; the callback only
// touches a static atomic and never unwinds or re-enters SQLite.
unsafe extern "C" fn profile(
    mask: c_uint,
    _: *mut c_void,
    statement: *mut c_void,
    _: *mut c_void,
) -> c_int {
    if mask == ffi::SQLITE_TRACE_PROFILE as c_uint {
        // SAFETY: PROFILE supplies a live sqlite3_stmt; reset avoids double counting.
        let steps = unsafe {
            ffi::sqlite3_stmt_status(statement.cast(), ffi::SQLITE_STMTSTATUS_VM_STEP, 1)
        };
        VM_STEPS.fetch_add(steps as u64, Ordering::Relaxed);
    }
    0
}

unsafe extern "C" fn instrument(
    connection: *mut ffi::sqlite3,
    _: *mut *mut c_char,
    _: *const ffi::sqlite3_api_routines,
) -> c_int {
    // SAFETY: SQLite owns this live connection; registration takes no ownership.
    unsafe {
        ffi::sqlite3_trace_v2(
            connection,
            ffi::SQLITE_TRACE_PROFILE as c_uint,
            Some(profile),
            std::ptr::null_mut(),
        )
    }
}

const PAGE_OVERHEAD: u64 = 24;
const MIB: u64 = 1024 * 1024;
const STEP_BYTES: u64 = 8 * MIB;
const STEP_CANDIDATES: i64 = 64;

/// Fixed overhead of one collection step in WAL frames, on top of one frame per page of
/// the 8 MiB it may delete: the queue and blob table leaves and interior pages the 64
/// deletes touch, the hash index, the freelist trunk pages, and page 1. It does not
/// depend on the number of blobs or of references. First measured on 4 KiB pages with
/// `normal_step_stays_inside_its_frame_budget`: 17 frames for 64 blobs of 128 KiB (the
/// registration of an oversized blob took 5); the constant leaves headroom for one more
/// level of b-tree and a further freelist trunk page.
const C_GC: u64 = 24;

/// Frames the migrations may write: v39's two new tables and hash index, v40's message
/// table, reference tables, indexes and header columns (all on empty tables here), the
/// schema page, page 1 and the pointer-map pages that account for the new pages (6 frames
/// with 10 rows and 12 with 100,000 when v39 alone was first measured; 19 and 34 with
/// v40 added: its DROP COLUMN rewrites the table and each ADD COLUMN the schema), and
/// v41's lane tables and indexes plus the rebuilt `threads` table (53 and 86 frames with v41
/// added; the threads copy of this empty table costs no rows), and v42 (the empty lesson
/// tables and their full-text triggers are rebuilt: 86 and 120 frames with v42 added), and
/// v43 (the provenance header columns and message table: 97 and 133 frames with v43 added),
/// and v44 (the event body format: two columns, the reference table and three accounting
/// triggers on an empty `events` table; 106 and 146 frames with v44 added), and v46 (the five
/// pull request tables, their indexes and fences; 126 and 181 frames with v46 added), whatever
/// v47 (delivery schema), and v48 (four Phase 2 tables, their indexes, three empty
/// lane header columns and fences: 255 frames with 100,000 rows), and v49 (the host chat submission
/// table with its index and fence: 270 frames with 100,000 rows). The row-independent
/// ceiling includes these schema pages; the VM-step comparison below still forbids scans.
// Full v38 -> latest open includes v50 (display title) and v51: three PR tables, their indexes and
// the outbox rebuild. Allow 40 additional fixed schema frames (observed 308
// total with 100,000 pre-existing rows). The independent VM-step scaling
// assertion below still forbids work proportional to those existing rows.
// v52 adds the management receipt table/indexes, four header columns and
// authority fences. These fixed schema objects add 24 frames (332 total with
// 100,000 rows); reserve 32 frames without relaxing the VM-step scaling check.
// v53 replaces provenance fences; v54 adds the empty handoff receipt table,
// indexes and lane-delete trigger. The full upgrade measured 354 frames with
// 100,000 rows (22 above v52), so budget 24 fixed schema frames.
// v56 adds one column to the empty limit-event table (a schema page rewrite and no row
// work: 377 frames with 100,000 rows); reserve 4 frames.
// v57 rebuilds the empty lane_closes table (its schema pages, index and three triggers,
// no row work: 391 frames with 100,000 rows); 14 frames and 4 reserved.
// v58 adds one empty WITHOUT ROWID receipt table, with no backfill or secondary
// index. Reserve 8 fixed schema frames; the independent VM-step comparison still
// forbids scans proportional to existing rows.
// v59 adds the empty lane instruction and receipt tables, one index, four triggers and
// replaces one outbox trigger (schema pages only, no row work); 22 frames and 4 reserved.
// v60 adds the resume intent table and fences: carry its independent 32 fixed
// schema-frame allowance. Keep VM-step scaling and collection budgets unchanged.
// v61 adds only graph schema: the complete probe measured 309/466 frames for
// 10/100,000 rows (135196 VM steps each on the final schema), versus the
// prior ceiling of 464.
// Add 4 fixed schema frames: the measured 2-frame increment plus 2 frames of
// schema/pointer-map placement headroom. recovery_06a_io independently checks
// v60 -> v61 row independence; the assertions below remain unchanged.
// v62 adds four empty restart evidence tables, one secondary index and two
// manifest invalidation triggers. The full-chain probe measured 498 frames
// with 100,000 rows (32 above v61). Reserve 32 fixed schema frames; keep
// the independent VM-step scaling and collection budgets unchanged.
// v63 (learning job queue: 2 tables, 1 index, 5 triggers) adds only fixed schema; it
// measured 20 frames above v61 on its own. Reserve 24 more fixed schema frames (the
// measured 20 plus 4 of placement headroom).
// v64 (learning attempts: state-constraint rebuild plus staging, publication and receipt
// tables, 5 rebuilt triggers) adds only fixed schema: the full-chain probe measured 547
// frames with 100,000 rows (29 above v63). Reserve 32 more fixed schema frames (the
// measured 29 plus 3 of placement headroom).
// v66: three plan tables and one index, fixed schema; the full-chain probe measured 590
// frames with 100,000 rows (23 above v65). Reserve 16 more fixed schema frames on top of
// the 13 v65 left unused.
// v65: four small restart evidence schema edits; measured 567 frames/100,000 rows
// versus 547 at v64. The allowance stays independent of existing content rows.
// v68: rebuild of thread_index_requests (new table, copy, rename, one index): the full-chain
// probe measured 604 frames with 100,000 rows (8 above the prior ceiling of 596). Reserve 12
// more fixed schema frames (the measured 8 plus 4 of placement headroom). This gate grows
// only `thread_runs`; the `thread_index_requests` table stays empty here. v68 copies every
// request row, so its cost does grow with the number of requests (request and target
// rows are kept, see thread_retention), and this gate does not check that cost.
// v69 adds the thread/cursor index on artifact_refs. With 4 KiB pages, empty
// artifact_refs and 10/100,000 existing thread_runs rows in this v38 -> latest probe,
// baseline main used 390/604 frames; v69 used 395/609 (+5 in both cases), and VM steps
// grew by 38 in both cases (217,895 -> 217,933). Add exactly those 5 fixed schema
// frames; the independent VM-step scaling assertion and collection budgets stay.
// v70 adds the two administrative audit tables with their four indexes and two triggers
// (empty here). The same probe measured 407/633 frames for 10/100,000 rows (395/609 at
// v69) with identical VM steps for both sizes (218,149), so the cost does not scale with
// rows; reserve exactly the 24 fixed schema frames seen with 100,000 rows.
// v71 adds the Q2 control/effect/progress tables and permanent-revocation trigger.
// The same probe measured 421/657 frames (407/633 at v70), with identical
// 218,304 VM steps for both sizes (+155 fixed steps). Reserve the measured 24
// fixed schema frames at 100,000 rows; collection and VM scaling budgets stay.
// v72 adds the CLI continuity tables (grants, clock) with two indexes, six triggers and
// the clock seed row. The same probe measured 434/681 frames for 10/100,000 rows (421/657
// at v71); reserve exactly the 24 fixed schema frames seen with 100,000 rows. The VM-step
// scaling assertion is unchanged and still passes: the migration reads no existing row.
// v73 adds only the empty goal usage table and its primary-key index. The fixed-main
// probe measured 434/681 frames and 218,557 VM steps; v73 measures 441/691 frames
// and 218,608 steps, identical steps at both row counts. Account for the 10 fixed
// schema frames without relaxing collection or unrelated-row scaling contracts.
// v74 adds six events-only history tables and minimal invalidation triggers.
// The history-only v39 -> latest probe measured 456/721 frames for 10/100,000 rows
// (434/681 at v72), with 218,982 VM steps at both sizes. Reserve the 40 fixed
// schema frames at 100,000 rows; collection and VM scaling budgets are unchanged.
// v75 adds activity/goal schema, bounded cursor seeds and source/fence triggers.
// The full probe measured 495/791 frames and exactly 221,082 VM steps at both
// 10 and 100,000 thread_runs rows (70 fixed frames above v74 at the large size).
// Add that measured fixed cost; retain collection and VM-step scaling budgets.
// v81 adds a row format column, retains the legacy progress table and creates its
// owner-free replacement. Its isolated 10/100,000 unrelated-thread probe writes
// 12/18 frames and exactly 16,892 VM steps at both sizes. Add only those measured
// 18 fixed schema frames (full-chain 519/817 frames, 245,142 steps at both sizes).
// Collection and unrelated-row VM-scaling limits remain unchanged.
// v82 recreates the three history triggers and invalidates the (empty) history state; the
// probe, which now runs v81 and v82 together, writes 20/27 frames and 21,827 VM steps at
// both sizes (v81 alone: 12/18), so 9 more fixed frames are reserved. No existing row is read.
// v84 adds a second history-trigger replacement. The isolated v81–v84 probe
// requires at most 8 more frames than v81–v83 and reads no unrelated thread history.
// v85 adds close columns, a partial index and a trigger. The v81–v85 probe
// writes 41/48 frames at 10/100,000 unrelated rows, with 40,351 steps at both
// sizes. Reserve only the additional 11 frames over the v84 budget of 37.
const V85_SCHEMA_FRAMES: u64 = 11;
// v86 upgrades restart headers and pre-populates the persistent DB identity.
const V86_RESTART_FRAMES: u64 = 12;
// v87 adds one index on an empty ledger. Two measured effects, kept apart:
// - the v39-to-v87 probe wrote 867 frames at 100,000 rows where the budget
//   summed to 863 before v87, so v87 itself adds 4 (VM steps do not follow the rows);
// - the v81-v85 probe starts from a database whose v87 index the undo chain dropped,
//   which costs it 1 more frame (49 against the 48 it wrote before).
const V87_UNDO_START_FRAMES: u64 = 1;
const V87_INDEX_FRAMES: u64 = 5;
// v88 drops the trigram `conversation_fts` table and its three triggers from a database whose
// v27 index is still present (the probe starts at v38). The v39-to-v88 probe writes
// 878 frames at 100,000 rows, 11 more than the 867 before v88; the VM steps do not follow
// the rows. The drop touches only the table's own pages, not unrelated thread rows.
const V88_FTS_DROP_FRAMES: u64 = 11;
const MIGRATION_FRAMES: u64 = V88_FTS_DROP_FRAMES
    + V87_INDEX_FRAMES
    + V86_RESTART_FRAMES
    + V85_SCHEMA_FRAMES
    + 8
    + 9
    + 18
    + 70
    + 24
    + 280
    + 40
    + 32
    + 24
    + 4
    + 14
    + 4
    + 8
    + 22
    + 4
    + 32
    + 4
    + 32
    + 24
    + 32
    + 16
    + 12
    + 5
    + 24
    + 24
    + 24
    + 10
    + 40;

const REF_TABLE: &str = "
    CREATE TABLE io_owner (id TEXT PRIMARY KEY);
    CREATE TABLE content_blob_refs_io (
        owner_id TEXT NOT NULL,
        blob_id INTEGER NOT NULL REFERENCES content_blobs(id),
        PRIMARY KEY (owner_id, blob_id),
        FOREIGN KEY (owner_id) REFERENCES io_owner(id) ON DELETE CASCADE
    ) WITHOUT ROWID;
    CREATE INDEX idx_content_blob_refs_io_blob ON content_blob_refs_io(blob_id);
    CREATE TRIGGER content_blob_refs_io_queue_gc AFTER DELETE ON content_blob_refs_io
    BEGIN
        INSERT OR IGNORE INTO content_blob_gc_queue(blob_id) VALUES (OLD.blob_id);
    END;";

fn config(path: &Path) -> StorageConfig {
    StorageConfig {
        db_path: path.to_path_buf(),
        // Maintenance is triggered explicitly; elapsed time must not change work.
        checkpoint_interval: std::time::Duration::from_secs(3_600),
        flush_interval: std::time::Duration::from_secs(3_600),
        ..StorageConfig::default()
    }
}

fn wal_bytes(path: &Path) -> u64 {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    std::fs::metadata(PathBuf::from(wal)).map_or(0, |meta| meta.len())
}

fn page_size(conn: &Connection) -> u64 {
    conn.pragma_query_value(None, "page_size", |row| row.get::<_, u32>(0).map(u64::from))
        .unwrap()
}

/// A migrated database with the reference table installed, opened by an observer that
/// has foreign keys on.
fn fresh(dir: &tempfile::TempDir) -> (PathBuf, Connection) {
    let path = dir.path().join("io.db");
    drop(Database::open(&config(&path)).unwrap());
    let observer = Connection::open(&path).unwrap();
    observer.pragma_update(None, "foreign_keys", true).unwrap();
    observer.execute_batch(REF_TABLE).unwrap();
    (path, observer)
}

/// `count` queued blobs of `bytes` stored bytes each that nothing refers to.
fn queue_blobs(conn: &Connection, count: i64, bytes: i64, tag: &str) {
    conn.execute_batch(&format!(
        "WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x + 1 FROM n WHERE x < {count} - 1)
         INSERT INTO content_blobs(hash, byte_len, codec, data)
         SELECT randomblob(32), {bytes}, 0, zeroblob({bytes}) FROM n;
         INSERT INTO content_blob_gc_queue(blob_id)
         SELECT id FROM content_blobs WHERE id NOT IN (SELECT blob_id FROM content_blob_refs_io)
             AND id NOT IN (SELECT blob_id FROM content_blob_gc_queue);
         -- {tag}"
    ))
    .unwrap();
}

/// WAL frames one explicit maintenance tick adds. A snapshot pinned by the observer keeps
/// the WAL from restarting, so growth is the frame volume.
fn tick_frames(path: &Path, observer: &Connection, handle: &storage::StorageHandle) -> u64 {
    let page = page_size(observer);
    observer.execute_batch("BEGIN").unwrap();
    let _: i64 = observer
        .query_row("SELECT COUNT(*) FROM content_blobs", [], |row| row.get(0))
        .unwrap();
    let before = wal_bytes(path);
    handle.checkpoint_now().unwrap();
    let frames = (wal_bytes(path) - before) / (page + PAGE_OVERHEAD);
    observer.execute_batch("COMMIT").unwrap();
    frames
}

fn blob_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM content_blobs", [], |row| row.get(0))
        .unwrap()
}

/// With nothing queued, a tick adds no WAL frame at all.
fn idle_tick_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (path, observer) = fresh(&dir);
    observer
        .execute_batch(
            "INSERT INTO content_blobs(hash, byte_len, codec, data) VALUES (randomblob(32), 3, 0, 'abc');
             INSERT INTO io_owner VALUES ('o');
             INSERT INTO content_blob_refs_io SELECT 'o', id FROM content_blobs;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    let storage = Storage::open(config(&path)).unwrap();
    let handle = storage.handle();
    // Settle whatever the first tick does for the other maintenance tasks.
    handle.checkpoint_now().unwrap();
    observer.execute_batch("BEGIN").unwrap();
    let _: i64 = observer
        .query_row("SELECT COUNT(*) FROM content_blobs", [], |row| row.get(0))
        .unwrap();
    let idle = wal_bytes(&path);
    for _ in 0..8 {
        handle.checkpoint_now().unwrap();
    }
    assert_eq!(wal_bytes(&path), idle, "an idle tick adds no WAL frames");
    observer.execute_batch("COMMIT").unwrap();
    storage.close();
}

/// One tick with 64 queued blobs totalling 8 MiB, with no retention job anywhere in the
/// database, deletes them all inside `ceil(8 MiB / page) + C_GC` frames.
fn normal_step_stays_inside_its_frame_budget() {
    let dir = tempfile::tempdir().unwrap();
    let (path, observer) = fresh(&dir);
    queue_blobs(
        &observer,
        STEP_CANDIDATES,
        (STEP_BYTES as i64) / STEP_CANDIDATES,
        "full",
    );
    observer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let page = page_size(&observer);
    let storage = Storage::open(config(&path)).unwrap();
    let handle = storage.handle();
    let frames = tick_frames(&path, &observer, &handle);
    let budget = STEP_BYTES.div_ceil(page) + C_GC;
    println!("collection step: {frames} frames (budget {budget}, page size {page})");
    assert_eq!(blob_count(&observer), 0, "the tick collected all 64 blobs");
    assert!(frames > 0, "the tick must have written");
    assert!(
        frames <= budget,
        "{frames} WAL frames exceed the budget {budget}"
    );
    // The delete frees overflow pages without writing them: far below one frame per page.
    assert!(frames < STEP_BYTES.div_ceil(page) / 4, "{frames} frames");
    storage.close();
}

/// A blob above the single-blob limit is registered for the exclusive phase, not deleted,
/// and registering costs a handful of frames.
fn oversized_blob_is_registered_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (path, observer) = fresh(&dir);
    queue_blobs(&observer, 1, 4 * MIB as i64 + 1, "big");
    queue_blobs(&observer, 3, 100, "small");
    observer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let storage = Storage::open(config(&path)).unwrap();
    let handle = storage.handle();
    let frames = tick_frames(&path, &observer, &handle);
    println!("oversized registration step: {frames} frames");
    assert!(frames <= C_GC, "{frames} frames");
    assert_eq!(blob_count(&observer), 1, "only the oversized blob is left");
    let registered: i64 = observer
        .query_row(
            "SELECT COUNT(*) FROM reclaim_oversized WHERE family_key = 'content-blobs'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(registered, 1);
    let queued: i64 = observer
        .query_row("SELECT COUNT(*) FROM content_blob_gc_queue", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(queued, 0);
    storage.close();
}

/// VM steps of the first tick with 64 small queued blobs and `refs` references to an
/// unrelated blob in the reference table.
fn tick_steps(refs: i64) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (path, observer) = fresh(&dir);
    observer
        .execute_batch(&format!(
            "INSERT INTO content_blobs(hash, byte_len, codec, data) VALUES (randomblob(32), 1, 0, 'x');
             WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x + 1 FROM n WHERE x < {refs} - 1)
             INSERT INTO io_owner SELECT printf('o%07d', x) FROM n;
             INSERT INTO content_blob_refs_io SELECT id, (SELECT MIN(id) FROM content_blobs)
                 FROM io_owner;"
        ))
        .unwrap();
    queue_blobs(&observer, STEP_CANDIDATES, 100, "steps");
    observer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let storage = Storage::open(config(&path)).unwrap();
    let handle = storage.handle();
    VM_STEPS.store(0, Ordering::Relaxed);
    handle.checkpoint_now().unwrap();
    let steps = VM_STEPS.load(Ordering::Relaxed);
    assert_eq!(blob_count(&observer), 1, "the 64 blobs were collected");
    storage.close();
    steps
}

/// The probes into the reference table go through its `blob_id` index, so the work of a
/// tick does not follow the size of the reference table.
fn tick_work_ignores_the_size_of_the_reference_table() {
    let small = tick_steps(100);
    let large = tick_steps(100_000);
    println!("collection tick: {small} VM steps with 100 refs, {large} with 100,000");
    assert!(small > 0, "the profiler must observe the tick");
    assert!(
        large <= small * 2,
        "1000x references must not scale the tick: {small} -> {large} VM steps"
    );
}

/// Historical aggregate budget through v88. Later migrations are measured on their own.
fn migration_cost(rows: i64) -> (u64, u64) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("io.db");
    Database::migrate_fixture_to(&config(&path), 88).unwrap();
    let observer = Connection::open(&path).unwrap();
    observer
        .execute_batch(&format!(
            "{undo_v46}
             {undo_v45}
             {undo_v44}
             {undo_v43}
             {undo_v40}
             DROP TABLE content_blob_gc_queue; DROP TABLE content_blobs;
             PRAGMA user_version = 38;
             WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x + 1 FROM n WHERE x < {rows} - 1)
             INSERT INTO thread_runs(run_id, thread_id, root_run_id, depth)
             SELECT printf('r-%07d', x), 't', 'r-0000000', 0 FROM n;
             PRAGMA wal_checkpoint(TRUNCATE);",
            undo_v46 = concat!(
                concat!(
                    include_str!("../undo/undo_v88.sql"),
                    include_str!("../undo/undo_v87.sql"),
                    include_str!("../undo/undo_v86.sql"),
                    include_str!("../undo/undo_v85.sql"),
                    include_str!("../undo/undo_v84.sql"),
                    include_str!("../undo/undo_v83.sql"),
                    include_str!("../undo/undo_v82.sql"),
                    include_str!("../undo/undo_v81.sql"),
                    include_str!("../undo/undo_v80.sql"),
                    include_str!("../undo/undo_v79.sql"),
                    include_str!("../undo/undo_v78.sql"),
                    include_str!("../undo/undo_v77.sql"),
                    include_str!("../undo/undo_v76.sql"),
                    include_str!("../undo/undo_v75.sql"),
                    include_str!("../undo/undo_v74.sql"),
                    include_str!("../undo/undo_v73.sql"),
                    include_str!("../undo/undo_v72.sql"),
                    include_str!("../undo/undo_v71.sql"),
                    include_str!("../undo/undo_v70.sql"),
                    include_str!("../undo/undo_v69.sql"),
                    include_str!("../undo/undo_v68.sql"),
                    include_str!("../undo/undo_v67.sql"),
                    include_str!("../undo/undo_v66.sql"),
                    include_str!("../undo/undo_v65.sql"),
                    include_str!("../undo/undo_v64.sql"),
                    include_str!("../undo/undo_v63.sql"),
                    include_str!("../undo/undo_v62.sql"),
                    include_str!("../undo/undo_v61.sql"),
                    include_str!("../undo/undo_v60.sql"),
                    include_str!("../undo/undo_v59.sql"),
                    include_str!("../undo/undo_v58.sql"),
                    include_str!("../undo/undo_v57.sql"),
                    include_str!("../undo/undo_v56.sql"),
                    include_str!("../undo/undo_v55.sql"),
                    include_str!("../undo/undo_v54.sql"),
                    include_str!("../undo/undo_v53.sql"),
                    include_str!("../undo/undo_v52.sql"),
                    include_str!("../undo/undo_v51.sql"),
                    include_str!("../undo/undo_v50.sql"),
                    include_str!("../undo/undo_v49.sql"),
                    include_str!("../undo/undo_v48.sql"),
                    include_str!("../undo/undo_v47.sql")
                ),
                include_str!("../undo/undo_v46.sql")
            ),
            undo_v45 = include_str!("../undo/undo_v45.sql"),
            undo_v44 = include_str!("../undo/undo_v44.sql"),
            undo_v43 = include_str!("../undo/undo_v43.sql"),
            undo_v40 = include_str!("../undo/undo_v40.sql"),
        ))
        .unwrap();
    let page = page_size(&observer);
    observer.execute_batch("BEGIN").unwrap();
    let _: i64 = observer
        .query_row("SELECT COUNT(*) FROM thread_runs", [], |row| row.get(0))
        .unwrap();
    let before = wal_bytes(&path);
    VM_STEPS.store(0, Ordering::Relaxed);
    Database::migrate_fixture_to(&config(&path), 88).unwrap();
    let frames = (wal_bytes(&path) - before) / (page + PAGE_OVERHEAD);
    let scanned = VM_STEPS.load(Ordering::Relaxed);
    println!("migrations v39 to v88 with {rows} rows: {frames} frames, {scanned} VM steps");
    observer.execute_batch("COMMIT").unwrap();
    let version: i64 = observer
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 88);
    let tables: i64 = observer
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('content_blobs', 'content_blob_gc_queue')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 2);
    (frames, scanned)
}

/// The full upgrade creates the blob tables and later schema objects: its writes
/// must not scale with unrelated thread/run rows already in the database.
fn migration_does_not_scale_with_existing_rows() {
    let (small, small_steps) = migration_cost(10);
    let (large, large_steps) = migration_cost(100_000);
    assert!(small > 0 && small <= MIGRATION_FRAMES, "{small} frames");
    assert!(
        large <= MIGRATION_FRAMES,
        "{large} frames with 100,000 rows"
    );
    assert!(small_steps > 0, "the profiler must observe the migration");
    assert!(
        large_steps <= small_steps * 2,
        "10 -> 100,000 rows changed the VM steps from {small_steps} to {large_steps}: \
         the migration must not read existing rows"
    );
}

// SQLite's profiler is registered for every connection of the process and adds to one
// counter, so the measurements share a single test and run one after another.
#[test]
fn content_blob_collection_is_bounded() {
    // SAFETY: instrument only registers a callback; it opens/closes no DB.
    unsafe { rusqlite::auto_extension::register_auto_extension(instrument) }.unwrap();
    idle_tick_writes_nothing();
    normal_step_stays_inside_its_frame_budget();
    oversized_blob_is_registered_not_deleted();
    tick_work_ignores_the_size_of_the_reference_table();
    recent_schema_has_fixed_cost_for_unrelated_thread_history();
    later_migrations_have_fixed_cost_for_unrelated_thread_history();
    migration_does_not_scale_with_existing_rows();
}

/// Isolate v81 onward. Only unrelated thread history grows; recovery and
/// delivery rows stay empty.
fn recent_schema_has_fixed_cost_for_unrelated_thread_history() {
    fn cost(rows: i64) -> (u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("owner-free.db");
        Database::migrate_fixture_to(&config(&path), 88).unwrap();
        let observer = Connection::open(&path).unwrap();
        observer
            .execute_batch(concat!(
                include_str!("../undo/undo_v88.sql"),
                include_str!("../undo/undo_v87.sql"),
                include_str!("../undo/undo_v86.sql"),
                include_str!("../undo/undo_v85.sql"),
                include_str!("../undo/undo_v84.sql"),
                include_str!("../undo/undo_v83.sql"),
                include_str!("../undo/undo_v82.sql"),
                include_str!("../undo/undo_v81.sql")
            ))
            .unwrap();
        observer
            .execute_batch(&format!(
                "PRAGMA user_version=80;
             WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x < {rows}-1)
             INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth)
             SELECT printf('r-%07d',x),'t','r-0000000',0 FROM n;
             PRAGMA wal_checkpoint(TRUNCATE);"
            ))
            .unwrap();
        observer.execute_batch("BEGIN").unwrap();
        observer
            .query_row("SELECT COUNT(*) FROM thread_runs", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let before = wal_bytes(&path);
        VM_STEPS.store(0, Ordering::Relaxed);
        apply_production_ddl(&path, 81..=85);
        let frames = (wal_bytes(&path) - before) / (page_size(&observer) + PAGE_OVERHEAD);
        let steps = VM_STEPS.load(Ordering::Relaxed);
        observer.execute_batch("COMMIT").unwrap();
        (frames, steps)
    }
    let small = cost(10);
    let large = cost(100_000);
    println!("v81 through v85: 10 rows {small:?}, 100,000 rows {large:?} (frames, VM steps)");
    assert!(
        small.0 > 0 && large.0 <= 29 + 8 + V85_SCHEMA_FRAMES + V87_UNDO_START_FRAMES,
        "bounded empty-schema DDL"
    );
    assert!(small.1 > 0, "profiler must observe DDL");
    assert_eq!(
        small.1, large.1,
        "unrelated thread history must not be scanned"
    );
}

fn apply_production_ddl(path: &Path, versions: std::ops::RangeInclusive<u32>) {
    let migrations =
        PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("src/migrations");
    let writer = Connection::open(path).unwrap();
    writer.pragma_update(None, "foreign_keys", true).unwrap();
    for version in versions {
        let sql = std::fs::read_to_string(migrations.join(format!("v{version}.sql"))).unwrap();
        let tx = writer.unchecked_transaction().unwrap();
        tx.execute_batch(&sql).unwrap();
        tx.pragma_update(None, "user_version", version).unwrap();
        tx.commit().unwrap();
    }
}

/// Isolate later migrations from the historical aggregate budget.
fn later_migrations_have_fixed_cost_for_unrelated_thread_history() {
    fn cost(version: u32, rows: i64) -> (u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("later-migration.db");
        Database::migrate_fixture_to(&config(&path), (version - 1).max(88)).unwrap();
        let observer = Connection::open(&path).unwrap();
        if version == 86 {
            observer
                .execute_batch(concat!(
                    include_str!("../undo/undo_v88.sql"),
                    include_str!("../undo/undo_v87.sql"),
                    include_str!("../undo/undo_v86.sql"),
                    "PRAGMA user_version=85; DELETE FROM retention_identity;"
                ))
                .unwrap();
        }
        observer
            .execute_batch(&format!(
                "WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n WHERE x < {rows}-1)
             INSERT INTO thread_runs(run_id,thread_id,root_run_id,depth)
             SELECT printf('r-%07d',x),'t','r-0000000',0 FROM n;
             PRAGMA wal_checkpoint(TRUNCATE);"
            ))
            .unwrap();
        observer.execute_batch("BEGIN").unwrap();
        observer
            .query_row("SELECT COUNT(*) FROM thread_runs", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let before = wal_bytes(&path);
        VM_STEPS.store(0, Ordering::Relaxed);
        apply_production_ddl(&path, version..=version);
        let frames = (wal_bytes(&path) - before) / (page_size(&observer) + PAGE_OVERHEAD);
        let steps = VM_STEPS.load(Ordering::Relaxed);
        observer.execute_batch("COMMIT").unwrap();
        (frames, steps)
    }
    // On an empty lane ledger v90 writes 5 frames at both sizes for the trigger
    // replacement and user_version. Allow one extra frame for page layout.
    for (version, budget) in [(86, V86_RESTART_FRAMES), (89, V86_RESTART_FRAMES), (90, 6)] {
        let small = cost(version, 10);
        let large = cost(version, 100_000);
        println!("v{version} only: 10 rows {small:?}, 100,000 rows {large:?} (frames, VM steps)");
        assert!((1..=budget).contains(&small.0));
        assert!((1..=budget).contains(&large.0));
        assert!(small.1 > 0);
        assert_eq!(small.1, large.1);
    }
}
