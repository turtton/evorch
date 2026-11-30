//! Physical admission and reclaim for the conversation index (ADR 0041 R3).
//!
//! `H = hard_limits.max_db_bytes`, `P = file_sizes().total()` (DB+WAL+SHM),
//! `F` = conservative bound of one foreground canonical transaction,
//! `R = max(R_floor, ceil(safety × F))`. Index writes stop at `P+G+R >= H` or
//! `WAL+G_wal >= max_wal` (equality stops) and resume only when BOTH hold with
//! the hysteresis `J` strictly below the limits and source writes run. These
//! are admission limits for the index only; canonical writes keep the hard
//! limit decision in `state.rs` and may use the reserve while the index pauses.

use rusqlite::Connection;

use crate::db::FileSizes;
use crate::thread_index::{
    CapacityState, IndexAccounting, IndexCapacityStatus, IndexPauseReason, PlannedGrowth,
};
use crate::{HardLimits, StorageError};

/// WAL frame header bytes added to every page written to the WAL.
const WAL_FRAME_HEADER: u64 = 24;
/// WAL file header bytes.
const WAL_HEADER: u64 = 32;
/// The wal-index (SHM) grows by 32 KiB per 4096 frames.
const SHM_CHUNK_BYTES: u64 = 32 * 1024;
const SHM_FRAMES_PER_CHUNK: u64 = 4096;

/// Values fixed by the ADR 0041 順序 5 start-gate measurement. They are an
/// admission policy derived from measured maxima, not universal upper bounds:
/// inputs outside the measured step envelope are never admitted (oversized).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapacityPolicy {
    /// `F`: largest measured foreground growth (snapshot / note / event).
    pub foreground_bound_bytes: u64,
    pub reserve_floor_bytes: u64,
    pub safety_numerator: u64,
    pub safety_denominator: u64,
    /// `J`.
    pub hysteresis_bytes: u64,
    /// Written pages per charged byte (per mille of `charged / page_size`).
    pub growth_pages_per_mille: u64,
    /// Constant pages covering B-tree splits (originally sized with FTS segment merges).
    /// Kept as is: the bound still has to cover page rewrites and splits of the
    /// block rows and their indexes, not only the dropped FTS table.
    pub growth_constant_pages: u64,
    /// Single-step write envelope; larger runs become `evicted(oversized)`.
    pub step_max_text_bytes: u64,
    pub step_max_blocks: u64,
    /// Eviction write growth per charged byte freed (per mille, in pages).
    pub delete_pages_per_mille: u64,
}

/// Fixed by the gate measurement on the real store copy (see ADR 0041
/// 「Phase B 順序 5 開始ゲートの計測」), taken while the trigram FTS table
/// still existed (dropped by migration v88). Every measured commit used at
/// most 88.5% of the WAL bound and 75.4% of the total bound below; with the
/// FTS writes gone the real growth is expected to be smaller, but that is not
/// measured (see below).
///
/// The per-mille coefficients multiply the *logical charge*. Accounting
/// version 2 no longer includes the FTS term, so the planned growth for the
/// same run is now smaller (about 30% of the old value for text-dominated
/// runs). The coefficients are deliberately not changed: they also cover the
/// block-row and index page rewrites, and the charge now approximates the bytes
/// actually stored. Whether 1.5 pages written per charged page (7 per page
/// freed) is still a sufficient bound without FTS has NOT been re-measured; it
/// needs a measurement on a real store after the FTS removal.
pub(crate) const MEASURED_POLICY: CapacityPolicy = CapacityPolicy {
    // Re-saving the largest snapshot (9.68 MB JSON): WAL 9,986,912 + main
    // file 9,846,784 + SHM 32,768.
    foreground_bound_bytes: 19_866_464,
    reserve_floor_bytes: 64 << 20,
    safety_numerator: 2,
    safety_denominator: 1,
    hysteresis_bytes: 16 << 20,
    growth_pages_per_mille: 1_500,
    growth_constant_pages: 256,
    // The E2E foreground gate exceeded its fixed latency bounds at 1 MiB.
    // ADR 0041 prescribes a 512 KiB retry (27 all-native runs are oversized).
    step_max_text_bytes: 512 << 10,
    step_max_blocks: 2_048,
    delete_pages_per_mille: 7_000,
};

/// Free pages one `incremental_vacuum` step returns to the file.
pub(crate) const VACUUM_STEP_PAGES: i64 = 64;

impl CapacityPolicy {
    /// `R = max(R_floor, ceil(safety × F))`.
    pub(crate) fn reserve_bytes(&self) -> u64 {
        let scaled = (u128::from(self.foreground_bound_bytes) * u128::from(self.safety_numerator))
            .div_ceil(u128::from(self.safety_denominator.max(1)));
        u64::try_from(scaled)
            .unwrap_or(u64::MAX)
            .max(self.reserve_floor_bytes)
    }

    /// Whether one run fits the measured single-step write envelope.
    pub(crate) fn within_step(&self, accounting: &IndexAccounting) -> bool {
        accounting.text_bytes <= self.step_max_text_bytes
            && accounting.block_count <= self.step_max_blocks
    }

    fn pages(&self, charged: u64, page_size: u64, per_mille: u64) -> Option<u64> {
        let scaled = u128::from(charged)
            .checked_mul(u128::from(per_mille))?
            .div_ceil(u128::from(page_size.checked_mul(1000)?));
        u64::try_from(scaled)
            .ok()?
            .checked_add(self.growth_constant_pages)
    }

    /// Physical upper bound of committing `accounting` (or deleting that many
    /// charged bytes when `deleting`). Existing freelist pages are measured
    /// free space the main file reuses before it grows; planned deletions are
    /// never credited. Unknown or overflowing bounds are `Unbounded`.
    pub(crate) fn planned_growth(
        &self,
        charged: u64,
        page_size: u64,
        freelist_bytes: u64,
        deleting: bool,
    ) -> PlannedGrowth {
        if page_size == 0 {
            return PlannedGrowth::Unbounded;
        }
        let per_mille = if deleting {
            self.delete_pages_per_mille
        } else {
            self.growth_pages_per_mille
        };
        let Some(pages) = self.pages(charged, page_size, per_mille) else {
            return PlannedGrowth::Unbounded;
        };
        let wal = pages
            .checked_mul(page_size + WAL_FRAME_HEADER)
            .and_then(|bytes| bytes.checked_add(WAL_HEADER));
        let db = pages
            .checked_mul(page_size)
            .map(|bytes| bytes.saturating_sub(freelist_bytes));
        let shm = (pages / SHM_FRAMES_PER_CHUNK + 1).checked_mul(SHM_CHUNK_BYTES);
        match (db, wal, shm) {
            (Some(db), Some(wal), Some(shm)) => PlannedGrowth::Bounded { db, wal, shm },
            _ => PlannedGrowth::Unbounded,
        }
    }
}

/// Inputs of one admission decision, all measured inside the writer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Measurement {
    pub sizes: FileSizes,
}

/// The shared `capacity_status` decision. `paused` selects the resume rule
/// (`+J`, strict) over the stop rule (equality stops).
pub(crate) fn evaluate(
    policy: &CapacityPolicy,
    limits: &HardLimits,
    enabled: bool,
    measured: Measurement,
    growth: PlannedGrowth,
    paused: bool,
) -> IndexCapacityStatus {
    let reserve = policy.reserve_bytes();
    let status = |state| IndexCapacityStatus {
        state,
        adjustment: None,
        operation: None,
        growth,
        max_db_bytes: limits.max_db_bytes,
        max_wal_bytes: limits.max_wal_bytes,
        db_bytes: measured.sizes.db,
        wal_bytes: measured.sizes.wal,
        shm_bytes: measured.sizes.shm,
        reserve_bytes: reserve,
        resume_hysteresis_bytes: policy.hysteresis_bytes,
    };
    let paused_by = |reason| status(CapacityState::IndexPaused(reason));
    if !enabled {
        return paused_by(IndexPauseReason::Disabled);
    }
    if limits.max_db_bytes <= reserve {
        return paused_by(IndexPauseReason::ReserveInsufficient);
    }
    let PlannedGrowth::Bounded { db, wal, shm } = growth else {
        return paused_by(IndexPauseReason::GrowthUnbounded);
    };
    let margin = if paused { policy.hysteresis_bytes } else { 0 };
    let total = u128::from(measured.sizes.total())
        + u128::from(db)
        + u128::from(wal)
        + u128::from(shm)
        + u128::from(reserve)
        + u128::from(margin);
    if total >= u128::from(limits.max_db_bytes) {
        return paused_by(IndexPauseReason::ReserveInsufficient);
    }
    let wal_total = u128::from(measured.sizes.wal) + u128::from(wal) + u128::from(margin);
    if wal_total >= u128::from(limits.max_wal_bytes) {
        return paused_by(IndexPauseReason::WalLimit);
    }
    status(CapacityState::Normal)
}

/// Result of one `PRAGMA wal_checkpoint(TRUNCATE)` attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckpointOutcome {
    /// The pragma's `busy` column: a reader or writer blocked the checkpoint.
    pub busy: bool,
    /// WAL frames when the checkpoint ran (`-1` when it could not run).
    pub log_frames: i64,
    /// Frames moved into the main file.
    pub checkpointed_frames: i64,
    /// The pragma itself failed with `SQLITE_BUSY` (no pragma row).
    pub locked: bool,
}

impl CheckpointOutcome {
    /// The WAL was fully checkpointed and truncated.
    pub(crate) fn complete(&self) -> bool {
        !self.locked && !self.busy && self.log_frames == self.checkpointed_frames
    }
}

/// `PRAGMA wal_checkpoint(TRUNCATE)` without waiting on readers; the outcome is
/// not [`complete`](CheckpointOutcome::complete) when a reader keeps frames that
/// could not be checkpointed. The busy handler is suspended for the call so a
/// pinned WAL never stalls the writer thread.
pub(crate) fn checkpoint_truncate(conn: &Connection) -> Result<CheckpointOutcome, StorageError> {
    // A checkpoint on the writer's own transaction cannot recover capacity.
    debug_assert!(
        conn.is_autocommit(),
        "checkpoint must be outside a transaction"
    );
    conn.busy_timeout(std::time::Duration::ZERO)?;
    let result = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    });
    // Same value `db.rs` installs on every connection.
    conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
    match result {
        Ok((busy, log_frames, checkpointed_frames)) => Ok(CheckpointOutcome {
            busy: busy != 0,
            log_frames,
            checkpointed_frames,
            locked: false,
        }),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            Ok(CheckpointOutcome {
                busy: true,
                log_frames: -1,
                checkpointed_frames: -1,
                locked: true,
            })
        }
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn page_size(conn: &Connection) -> Result<u64, StorageError> {
    let size: i64 = conn.pragma_query_value(None, "page_size", |row| row.get(0))?;
    u64::try_from(size).map_err(|_| StorageError::OutOfRange("page_size"))
}

pub(crate) fn freelist_bytes(conn: &Connection, page_size: u64) -> Result<u64, StorageError> {
    let pages: i64 = conn.pragma_query_value(None, "freelist_count", |row| row.get(0))?;
    let pages = u64::try_from(pages).map_err(|_| StorageError::OutOfRange("freelist_count"))?;
    Ok(pages.saturating_mul(page_size))
}

pub(crate) fn incremental_vacuum_enabled(conn: &Connection) -> Result<bool, StorageError> {
    const AUTO_VACUUM_INCREMENTAL: i64 = 2;
    let mode: i64 = conn.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
    Ok(mode == AUTO_VACUUM_INCREMENTAL)
}
