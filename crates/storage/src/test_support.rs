//! Test-only transaction inspection and cross-thread read accounting.
pub use crate::history::meter::HistoryCounts;
pub use crate::history::meter::support::{HistoryMeter, meter_history};
use rusqlite::{Connection, TransactionState};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, Weak},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanStopWriterStep {
    AuditAccept(String),
    BeforeAcceptAck(String),
    OtherAudit,
    Barrier,
    Seal,
    Other,
}

pub type CleanStopWriterObserver = Arc<dyn Fn(CleanStopWriterStep) + Send + Sync>;

/// Called with the run ID of a `save_resume_intent` request after the request
/// reached this writer's queue and before its caller waits for the ACK.
pub type ResumeIntentSentObserver = Arc<dyn Fn(&str) + Send + Sync>;

/// Inspect just this SQLite connection, including a snapshot pinned by an
/// unfinished statement in autocommit mode.
pub fn has_active_transaction(db: &crate::Database) -> Result<bool, crate::StorageError> {
    Ok(!db.conn.is_autocommit()
        || db.conn.transaction_state(Some(rusqlite::MAIN_DB))? != TransactionState::None)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BodyReadCounts {
    /// Requested blob refs (including failures) or returned full receipt bodies.
    pub calls: u64,
    /// Successfully decoded text bytes, before any ReadBody chunking/redaction.
    pub bytes: u64,
}
#[derive(Debug, Default)]
pub struct BodyReadMeter(Mutex<BodyReadCounts>);
impl BodyReadMeter {
    #[must_use]
    pub fn counts(&self) -> BodyReadCounts {
        *self.0.lock().unwrap()
    }
}
type Meters = HashMap<String, Weak<BodyReadMeter>>;
fn meters() -> &'static Mutex<Meters> {
    static METERS: OnceLock<Mutex<Meters>> = OnceLock::new();
    METERS.get_or_init(Mutex::default)
}
/// Meter explicit blob resolution and full host-receipt reads. File-backed
/// databases are keyed by SQLite path so the meter sees all readers of the same
/// store. Deferred event descriptors and bounded inline text are not full reads.
///
/// # Panics
/// Requires a file-backed database, so readers on other threads share its key.
#[must_use]
pub fn meter_full_body_reads(db: &crate::Database) -> Arc<BodyReadMeter> {
    let path = db
        .conn
        .path()
        .filter(|p| !p.is_empty())
        .expect("file-backed database");
    let mut meters = meters().lock().unwrap();
    meters.retain(|_, meter| meter.strong_count() > 0);
    if let Some(existing) = meters.get(path).and_then(Weak::upgrade) {
        return existing;
    }
    let meter = Arc::new(BodyReadMeter::default());
    meters.insert(path.to_owned(), Arc::downgrade(&meter));
    meter
}
pub(crate) fn record(conn: &Connection, calls: u64, bytes: u64) {
    let meter = conn
        .path()
        .and_then(|p| meters().lock().unwrap().get(p).and_then(Weak::upgrade));
    if let Some(meter) = meter {
        let mut counts = meter.0.lock().unwrap();
        counts.calls = counts.calls.saturating_add(calls);
        counts.bytes = counts.bytes.saturating_add(bytes);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventRowCounts {
    /// Event rows fetched by id to be decoded, whether or not they were handed over.
    pub rows_fetched: u64,
}
#[derive(Debug, Default)]
pub struct EventRowMeter(Mutex<EventRowCounts>);
impl EventRowMeter {
    #[must_use]
    pub fn counts(&self) -> EventRowCounts {
        *self.0.lock().unwrap()
    }
}
type RowMeters = HashMap<String, Weak<EventRowMeter>>;
fn row_meters() -> &'static Mutex<RowMeters> {
    static METERS: OnceLock<Mutex<RowMeters>> = OnceLock::new();
    METERS.get_or_init(Mutex::default)
}
/// Meter the event rows the id-driven transcript readers fetch, on every connection to
/// the same file.
///
/// # Panics
/// Requires a file-backed database, so readers on other threads share its key.
#[must_use]
pub fn meter_event_rows(db: &crate::Database) -> Arc<EventRowMeter> {
    let path = db
        .conn
        .path()
        .filter(|p| !p.is_empty())
        .expect("file-backed database");
    let mut meters = row_meters().lock().unwrap();
    meters.retain(|_, meter| meter.strong_count() > 0);
    if let Some(existing) = meters.get(path).and_then(Weak::upgrade) {
        return existing;
    }
    let meter = Arc::new(EventRowMeter::default());
    meters.insert(path.to_owned(), Arc::downgrade(&meter));
    meter
}
pub(crate) fn record_event_rows(conn: &Connection, rows: u64) {
    if rows == 0 {
        return;
    }
    let meter = conn
        .path()
        .and_then(|p| row_meters().lock().unwrap().get(p).and_then(Weak::upgrade));
    if let Some(meter) = meter {
        let mut counts = meter.0.lock().unwrap();
        counts.rows_fetched = counts.rows_fetched.saturating_add(rows);
    }
}
