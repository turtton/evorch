//! The ledger inside an environment: per-call records and the execution gate.
//!
//! | file | written | bound |
//! |---|---|---|
//! | `<id>.start` | before anything runs; the executor holds a flock on it while the call lives | 4 KiB |
//! | `<id>.result` | when the tool returns | 31 MiB |
//! | `<id>.stop` | only when everything the call started is proven stopped, or nothing ran | 1 KiB |
//! | `gate` | the holder of the right to run ([`crate::gate`]) | 1 KiB |
//! | `fence` | the one executor allowed to start calls | 1 KiB |
//! | `id` | identity of this ledger, diagnostic only | 64 B |
//!
//! Publishing and being durable are different things: a record is durable only after the
//! directory is synced, and a reader syncs the directory before it takes a `.stop` as
//! final. A record that cannot be read affects only its own id, except the gate, which
//! blocks. Records are kept as long as the environment exists.
//!
//! Every function here does synchronous file I/O; the executor calls none of them from its
//! control runtime.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rustix::fs::OFlags;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::call_thread::within_bounds;
use crate::faults::{Faults, Point};
use crate::gate::{GATE_FILE, Gate, GateRecord, MAX_GATE};
use crate::layout::{LEDGER_DIR, STATE_DIR};
use crate::protocol::{
    BlockedReason, CancelCause, GateStatus, GateSummary, LedgerInfo, ListEntry, Listed,
    ListedLedger, MAX_ID_TEXT, MAX_LIST_BYTES, MAX_LIST_ENTRIES, MAX_RESULT_RECORD, Outcome,
    RejectReason, State, UnknownReason, VERSION, WireResult, is_call_id, to_bounded_json,
};

const MAX_START: usize = 4 * 1024;
const MAX_STOP: usize = 1024;
const MAX_FENCE: usize = 1024;
const MAX_ID_FILE: usize = 64;
const ACCEPT_LOCK: &str = "lock";
/// Held shared from the creation of a temporary file to its publication; the cleanup needs
/// it exclusively.
const TEMPORARY_LOCK: &str = "tmp.lock";
const TEMPORARY_PREFIX: &str = ".tmp-";
const FENCE_FILE: &str = "fence";
const ID_FILE: &str = "id";
const OVERSIZE_RESULT: &str = "the tool result is larger than the ledger can hold";

#[derive(Debug, Serialize, Deserialize)]
struct StartRecord {
    v: u32,
    id: String,
    tool: String,
    run_id: String,
    call_id: String,
    parent_call_id: Option<String>,
    instance: String,
    started_at: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ResultRecord {
    v: u32,
    id: String,
    at: u64,
    result: WireResult,
}

/// What a `.stop` record proves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopOutcome {
    Completed,
    Cancelled,
    NotExecuted,
}

#[derive(Debug, Serialize, Deserialize)]
struct StopRecord {
    v: u32,
    id: String,
    at: u64,
    outcome: StopOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cause: Option<CancelCause>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FenceRecord {
    v: u32,
    instance: String,
}

/// The fields of a call the ledger records; arguments are not among them.
#[derive(Debug, Clone)]
pub(crate) struct CallKey {
    pub id: String,
    pub tool: String,
    pub run_id: String,
    pub call_id: String,
    pub parent_call_id: Option<String>,
}

/// The flock that says the executor running a call is alive. Dropping it releases it.
#[derive(Debug)]
pub(crate) struct CallLock(#[expect(dead_code, reason = "held for its flock")] File);

#[derive(Debug)]
pub(crate) enum Admit {
    /// The gate names this call durably: the right to run it is taken.
    Admitted(CallLock),
    /// A live answer: this call was not run.
    Refused(Outcome),
}

#[derive(Debug)]
enum ReadRecord {
    Missing,
    Bytes(Vec<u8>),
    Oversize,
    Failed,
}

#[derive(Debug)]
enum PublishError {
    Exists,
    NotPublished(io::Error),
    /// Readers may see the record, but it is not known to survive a crash.
    NotDurable(io::Error),
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn no_follow() -> i32 {
    OFlags::NOFOLLOW.bits().cast_signed()
}

fn open_record(path: &Path) -> io::Result<File> {
    // Non-blocking, so that a FIFO in the place of a record cannot hang a reader.
    let flags = (OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed();
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::other("a record is not a regular file"))
    }
}

fn read_open(file: &File, limit: usize) -> ReadRecord {
    let limit_bytes = limit as u64;
    match file.metadata() {
        Ok(meta) if meta.len() > limit_bytes => return ReadRecord::Oversize,
        Ok(_) => {}
        Err(_) => return ReadRecord::Failed,
    }
    let mut bytes = Vec::new();
    match file.take(limit_bytes + 1).read_to_end(&mut bytes) {
        Ok(_) if bytes.len() > limit => ReadRecord::Oversize,
        Ok(_) => ReadRecord::Bytes(bytes),
        Err(_) => ReadRecord::Failed,
    }
}

fn read_record(path: &Path, limit: usize) -> ReadRecord {
    match open_record(path) {
        Ok(file) => read_open(&file, limit),
        Err(error) if error.kind() == io::ErrorKind::NotFound => ReadRecord::Missing,
        Err(_) => ReadRecord::Failed,
    }
}

/// A versioned record that names `id`.
fn parse<T: DeserializeOwned>(bytes: &[u8], id: &str, key: fn(&T) -> (u32, &str)) -> Option<T> {
    let record: T = serde_json::from_slice(bytes).ok()?;
    let (version, named) = key(&record);
    (version == VERSION && named == id).then_some(record)
}

/// The `.result` record of a call that returned `result`. A result too large for the record
/// is replaced by a fixed error, which is also what the caller must then report.
pub(crate) fn result_record(id: &str, result: &mut WireResult) -> io::Result<Vec<u8>> {
    let mut record = ResultRecord {
        v: VERSION,
        id: id.to_owned(),
        at: now(),
        result: result.clone(),
    };
    if let Ok(bytes) = to_bounded_json(&record, MAX_RESULT_RECORD) {
        return Ok(bytes);
    }
    *result = WireResult::error(OVERSIZE_RESULT);
    record.result = result.clone();
    Ok(serde_json::to_vec(&record)?)
}

/// The result of `start`'s call that a `.result` record holds, if it is within the bounds of
/// what this executor sends.
fn recorded_result(bytes: &[u8], start: &StartRecord) -> Option<WireResult> {
    let record = parse::<ResultRecord>(bytes, &start.id, |r| (r.v, &r.id))?;
    let child = start.parent_call_id.is_some();
    within_bounds(&start.tool, child, &record.result).then_some(record.result)
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// The ledger below an environment's root.
#[derive(Debug, Clone)]
pub struct Ledger {
    root: PathBuf,
    dir: PathBuf,
    faults: Faults,
}

impl Ledger {
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            dir: root.join(LEDGER_DIR),
            faults: Faults::new(root),
        }
    }

    fn record(&self, id: &str, kind: &str) -> PathBuf {
        self.dir.join(format!("{id}.{kind}"))
    }

    fn lock_file(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(no_follow())
            .open(self.dir.join(name))
    }

    /// Serialises initialisation and admission across every executor of the environment.
    fn accept_lock(&self) -> io::Result<File> {
        let lock = self.lock_file(ACCEPT_LOCK)?;
        lock.lock()?;
        Ok(lock)
    }

    /// Writes `bytes` to a temporary file and moves it to `name`, durably. With
    /// `exclusive`, an existing `name` is not replaced and the returned file holds an
    /// exclusive flock on the published inode.
    fn publish(
        &self,
        record: &str,
        name: &Path,
        bytes: &[u8],
        exclusive: bool,
    ) -> Result<File, PublishError> {
        use PublishError::{Exists, NotDurable, NotPublished};
        let guard = self.lock_file(TEMPORARY_LOCK).map_err(NotPublished)?;
        guard.lock_shared().map_err(NotPublished)?;
        let temporary = self
            .dir
            .join(format!("{TEMPORARY_PREFIX}{}", uuid::Uuid::new_v4()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(no_follow())
            .open(&temporary)
            .map_err(NotPublished)?;
        let moved = (|| {
            if exclusive {
                file.try_lock()
                    .map_err(|error| NotPublished(error.into()))?;
            }
            file.write_all(bytes).map_err(NotPublished)?;
            file.sync_all().map_err(NotPublished)?;
            self.faults
                .publication(record, Point::BeforeRename)
                .map_err(NotPublished)?;
            if exclusive {
                fs::hard_link(&temporary, name).map_err(|error| {
                    if error.kind() == io::ErrorKind::AlreadyExists {
                        Exists
                    } else {
                        NotPublished(error)
                    }
                })
            } else {
                fs::rename(&temporary, name).map_err(NotPublished)
            }
        })();
        let done = moved.and_then(|()| {
            self.faults
                .publication(record, Point::AfterRename)
                .and_then(|()| self.faults.publication(record, Point::SyncDir))
                .and_then(|()| sync_directory(&self.dir))
                .map_err(NotDurable)
        });
        // Gone already after a rename.
        let _ = fs::remove_file(&temporary);
        done?;
        self.faults
            .publication(record, Point::Published)
            .map_err(NotDurable)?;
        drop(guard);
        Ok(file)
    }

    fn publish_json<T: Serialize>(&self, record: &str, name: &Path, value: &T) -> io::Result<()> {
        let bytes = serde_json::to_vec(value)?;
        match self.publish(record, name, &bytes, false) {
            Ok(_) => Ok(()),
            Err(PublishError::Exists) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(PublishError::NotPublished(error) | PublishError::NotDurable(error)) => Err(error),
        }
    }

    fn write_gate(&self, holder: Option<&str>, instance: &str) -> io::Result<()> {
        let gate = GateRecord {
            v: VERSION,
            holder: holder.map(str::to_owned),
            instance: instance.to_owned(),
            at: now(),
        };
        self.publish_json("gate", &self.dir.join(GATE_FILE), &gate)
    }

    fn names(&self) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        Ok(names)
    }

    /// Prepares the ledger and makes `instance` the only one that may start calls. Runs
    /// once per executor, after a valid hello.
    ///
    /// # Errors
    /// The ledger could not be prepared or the fence could not be taken.
    pub fn open(&self, instance: &str) -> io::Result<LedgerInfo> {
        let state = self.root.join(STATE_DIR);
        fs::create_dir_all(&state)?;
        match fs::create_dir(&self.dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&self.dir)?.is_dir() {
            return Err(io::Error::other("the ledger is not a directory"));
        }
        // Whoever created it: that executor may not have synced it yet, or may have failed.
        sync_directory(&state)?;
        sync_directory(&self.root)?;
        let accept = self.accept_lock()?;

        let has_records = self.names()?.iter().any(|name| {
            [".start", ".result", ".stop"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        });
        // A missing gate beside records stays missing: it may have had a holder.
        if !exists(&self.dir.join(GATE_FILE))? && !has_records {
            self.write_gate(None, instance)?;
        }

        let id_path = self.dir.join(ID_FILE);
        let id = match read_record(&id_path, MAX_ID_FILE) {
            ReadRecord::Missing => {
                let id = uuid::Uuid::new_v4().to_string();
                match self.publish("id", &id_path, id.as_bytes(), false) {
                    Ok(_) => Some(id),
                    Err(_) => None,
                }
            }
            ReadRecord::Bytes(bytes) => String::from_utf8(bytes).ok().filter(|id| is_call_id(id)),
            ReadRecord::Oversize | ReadRecord::Failed => None,
        };

        // Only when no writer holds a temporary file.
        let cleanup = self.lock_file(TEMPORARY_LOCK)?;
        if cleanup.try_lock().is_ok() {
            for name in self.names()? {
                if name.starts_with(TEMPORARY_PREFIX) {
                    let _ = fs::remove_file(self.dir.join(name));
                }
            }
        }
        drop(cleanup);

        let fence = FenceRecord {
            v: VERSION,
            instance: instance.to_owned(),
        };
        self.publish_json("fence", &self.dir.join(FENCE_FILE), &fence)?;
        drop(accept);
        Ok(LedgerInfo {
            damaged: id.is_none(),
            id,
        })
    }

    /// Takes the right to run `call`, or says why not. The right is taken when the gate
    /// naming it is durable.
    pub(crate) fn admit(&self, call: &CallKey, instance: &str) -> Admit {
        let rejected = |reason| Admit::Refused(Outcome::Rejected { reason });
        if !is_call_id(&call.id) {
            return rejected(RejectReason::InvalidId);
        }
        let ids = [
            Some(&call.run_id),
            Some(&call.call_id),
            call.parent_call_id.as_ref(),
        ];
        if ids.into_iter().flatten().any(|id| id.len() > MAX_ID_TEXT) {
            return rejected(RejectReason::InvalidRequest);
        }
        let start = StartRecord {
            v: VERSION,
            id: call.id.clone(),
            tool: call.tool.clone(),
            run_id: call.run_id.clone(),
            call_id: call.call_id.clone(),
            parent_call_id: call.parent_call_id.clone(),
            instance: instance.to_owned(),
            started_at: now(),
        };
        // Escaping can push ids within their bound over the record's.
        let Ok(start) = to_bounded_json(&start, MAX_START) else {
            return rejected(RejectReason::InvalidRequest);
        };
        let Ok(_accept) = self.accept_lock() else {
            return rejected(RejectReason::LedgerIo);
        };

        match read_record(&self.dir.join(FENCE_FILE), MAX_FENCE) {
            ReadRecord::Bytes(bytes) => match serde_json::from_slice::<FenceRecord>(&bytes) {
                Ok(fence) if fence.v == VERSION && fence.instance == instance => {}
                Ok(_) => return Admit::Refused(Outcome::Superseded),
                Err(_) => return rejected(RejectReason::LedgerIo),
            },
            _ => return rejected(RejectReason::LedgerIo),
        }

        for kind in ["start", "result", "stop"] {
            match exists(&self.record(&call.id, kind)) {
                Ok(false) => {}
                Ok(true) => {
                    let state = self.state(&call.id).summary();
                    return Admit::Refused(Outcome::Duplicate { state });
                }
                Err(_) => return rejected(RejectReason::LedgerIo),
            }
        }

        let blocked = |holder, holder_state, reason| {
            Admit::Refused(Outcome::Blocked {
                holder,
                holder_state,
                reason,
            })
        };
        match self.gate() {
            Gate::Holder(None) => {}
            Gate::Holder(Some(holder)) => {
                let state = self.state(&holder).summary();
                if !state.state.is_final() {
                    return blocked(Some(holder), Some(state), BlockedReason::Held);
                }
            }
            Gate::Unreadable => return blocked(None, None, BlockedReason::GateUnreadable),
            Gate::Missing => return blocked(None, None, BlockedReason::GateMissing),
        }

        let lock = match self.publish("start", &self.record(&call.id, "start"), &start, true) {
            Ok(file) => CallLock(file),
            Err(PublishError::Exists) => {
                let state = self.state(&call.id).summary();
                return Admit::Refused(Outcome::Duplicate { state });
            }
            // No start record: there is nothing a `.stop` could settle.
            Err(PublishError::NotPublished(_)) => return rejected(RejectReason::LedgerIo),
            Err(PublishError::NotDurable(_)) => {
                self.settle_unstarted(&call.id);
                return rejected(RejectReason::LedgerIo);
            }
        };
        if self.write_gate(Some(&call.id), instance).is_err() {
            // The gate may or may not name this call now; only its own `.stop` settles it.
            self.settle_unstarted(&call.id);
            return rejected(RejectReason::LedgerIo);
        }
        Admit::Admitted(lock)
    }

    /// Best effort: if this fails too, the call is not final and a gate naming it blocks.
    fn settle_unstarted(&self, id: &str) {
        let _ = self.write_stop(id, StopOutcome::NotExecuted, None);
    }

    /// Records what the tool returned, as [`result_record`] encoded it.
    pub(crate) fn write_result(&self, id: &str, record: &[u8]) -> io::Result<()> {
        match self.publish("result", &self.record(id, "result"), record, false) {
            Ok(_) => Ok(()),
            Err(PublishError::Exists) => Err(io::ErrorKind::AlreadyExists.into()),
            Err(PublishError::NotPublished(error) | PublishError::NotDurable(error)) => Err(error),
        }
    }

    /// Records the proof that nothing of the call is running.
    pub(crate) fn write_stop(
        &self,
        id: &str,
        outcome: StopOutcome,
        cause: Option<CancelCause>,
    ) -> io::Result<()> {
        let record = StopRecord {
            v: VERSION,
            id: id.to_owned(),
            at: now(),
            outcome,
            cause,
        };
        self.publish_json("stop", &self.record(id, "stop"), &record)
    }

    /// The state a `.stop` record gives, or `None` when there is none.
    fn stopped(&self, id: &str) -> Option<State> {
        let unknown = |reason| Some(State::Unknown { reason });
        let bytes = match read_record(&self.record(id, "stop"), MAX_STOP) {
            ReadRecord::Missing => return None,
            ReadRecord::Bytes(bytes) => bytes,
            ReadRecord::Oversize => return unknown(UnknownReason::Oversize),
            ReadRecord::Failed => return unknown(UnknownReason::StopUnreadable),
        };
        let Some(stop) = parse::<StopRecord>(&bytes, id, |r| (r.v, &r.id)) else {
            return unknown(UnknownReason::StopUnreadable);
        };
        // The writer may not have synced the directory yet, or may have failed to.
        if self.faults.reader_sync() || sync_directory(&self.dir).is_err() {
            return unknown(UnknownReason::Unsynced);
        }
        let start = match self.start(id) {
            Ok(Some(start)) => start,
            Ok(None) => return unknown(UnknownReason::Contradiction),
            Err(reason) => return unknown(reason),
        };
        let result = read_record(&self.record(id, "result"), MAX_RESULT_RECORD);
        Some(match stop.outcome {
            StopOutcome::Completed => match result {
                ReadRecord::Bytes(bytes) => recorded_result(&bytes, &start)
                    .map_or(State::FinishedUnreadable, |result| State::Finished {
                        result,
                    }),
                _ => State::FinishedUnreadable,
            },
            StopOutcome::Cancelled | StopOutcome::NotExecuted => match result {
                ReadRecord::Missing if stop.outcome == StopOutcome::Cancelled => State::Interrupted,
                ReadRecord::Missing => State::NotExecuted,
                _ => State::Unknown {
                    reason: UnknownReason::Contradiction,
                },
            },
        })
    }

    fn start(&self, id: &str) -> Result<Option<StartRecord>, UnknownReason> {
        match read_record(&self.record(id, "start"), MAX_START) {
            ReadRecord::Missing => Ok(None),
            ReadRecord::Bytes(bytes) => parse::<StartRecord>(&bytes, id, |r| (r.v, &r.id))
                .map(Some)
                .ok_or(UnknownReason::Io),
            ReadRecord::Oversize => Err(UnknownReason::Oversize),
            ReadRecord::Failed => Err(UnknownReason::Io),
        }
    }

    /// The `.result` of a call that is not final: `Ok(None)` without one.
    fn pending_result(
        &self,
        start: &StartRecord,
    ) -> Result<Option<Option<WireResult>>, UnknownReason> {
        match read_record(&self.record(&start.id, "result"), MAX_RESULT_RECORD) {
            ReadRecord::Missing => Ok(None),
            ReadRecord::Bytes(bytes) => Ok(Some(recorded_result(&bytes, start))),
            ReadRecord::Oversize => Err(UnknownReason::Oversize),
            ReadRecord::Failed => Ok(Some(None)),
        }
    }

    /// What the records say about `id`. Reads only, and takes no admission lock.
    #[must_use]
    pub fn state(&self, id: &str) -> State {
        if !is_call_id(id) {
            return State::Unknown {
                reason: UnknownReason::InvalidId,
            };
        }
        self.live_state(id)
            .unwrap_or_else(|reason| State::Unknown { reason })
    }

    fn live_state(&self, id: &str) -> Result<State, UnknownReason> {
        if let Some(state) = self.stopped(id) {
            return Ok(state);
        }
        let file = match open_record(&self.record(id, "start")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return match exists(&self.record(id, "result")) {
                    Ok(false) => Ok(State::NoRecord),
                    Ok(true) => Err(UnknownReason::Contradiction),
                    Err(_) => Err(UnknownReason::Io),
                };
            }
            Err(_) => return Err(UnknownReason::Io),
        };
        let start = match read_open(&file, MAX_START) {
            ReadRecord::Bytes(bytes) => {
                parse::<StartRecord>(&bytes, id, |r| (r.v, &r.id)).ok_or(UnknownReason::Io)?
            }
            ReadRecord::Oversize => return Err(UnknownReason::Oversize),
            ReadRecord::Missing | ReadRecord::Failed => return Err(UnknownReason::Io),
        };
        // Shared, so that two readers never take each other for a live executor.
        match file.try_lock_shared() {
            Err(TryLockError::WouldBlock) => Ok(match self.pending_result(&start)? {
                Some(result) => State::Stopping { result },
                None => State::Running,
            }),
            Err(TryLockError::Error(_)) => Err(UnknownReason::Io),
            Ok(()) => {
                // The executor may have written its proof and released the lock meanwhile.
                if let Some(state) = self.stopped(id) {
                    return Ok(state);
                }
                Ok(match self.pending_result(&start)? {
                    Some(result) => State::ResultUnsettled { result },
                    None => State::StopUnconfirmed,
                })
            }
        }
    }

    fn gate(&self) -> Gate {
        match read_record(&self.dir.join(GATE_FILE), MAX_GATE) {
            ReadRecord::Missing => Gate::Missing,
            ReadRecord::Bytes(bytes) => GateRecord::parse(&bytes)
                .map_or(Gate::Unreadable, |record| Gate::Holder(record.holder)),
            ReadRecord::Oversize | ReadRecord::Failed => Gate::Unreadable,
        }
    }

    #[must_use]
    pub fn gate_summary(&self) -> GateSummary {
        let (status, holder) = match self.gate() {
            Gate::Holder(holder) => (GateStatus::Ok, holder),
            Gate::Unreadable => (GateStatus::Unreadable, None),
            Gate::Missing => (GateStatus::Missing, None),
        };
        GateSummary {
            status,
            holder_state: holder.as_deref().map(|id| self.state(id).summary()),
            holder,
        }
    }

    /// The calls of `run_id` whose `call_id` or `parent_call_id` is among `call_ids`.
    #[must_use]
    pub fn list(&self, req: u64, run_id: &str, call_ids: &[String]) -> Listed {
        let wanted: BTreeSet<&str> = call_ids.iter().map(String::as_str).collect();
        let present = fs::symlink_metadata(&self.dir).is_ok_and(|meta| meta.is_dir());
        let id_ok = matches!(
            read_record(&self.dir.join(ID_FILE), MAX_ID_FILE),
            ReadRecord::Bytes(bytes) if std::str::from_utf8(&bytes).is_ok_and(is_call_id)
        );
        let mut listed = Listed {
            req,
            entries: Vec::new(),
            complete: false,
            ledger: ListedLedger { present, id_ok },
            gate: self.gate_summary(),
            unreadable: 0,
            orphans: 0,
            oversize: 0,
            scan_errors: 0,
            truncated: false,
        };
        let mut names = BTreeSet::new();
        match fs::read_dir(&self.dir) {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => {
                            names.insert(entry.file_name().to_string_lossy().into_owned());
                        }
                        Err(_) => listed.scan_errors += 1,
                    }
                }
            }
            Err(_) => listed.scan_errors += 1,
        }
        let mut bytes = 0;
        for name in &names {
            let Some((id, kind)) = name.rsplit_once('.') else {
                continue;
            };
            match kind {
                "result" | "stop" => {
                    if !names.contains(&format!("{id}.start")) {
                        listed.orphans += 1;
                    }
                    continue;
                }
                "start" => {}
                _ => continue,
            }
            if !is_call_id(id) {
                listed.unreadable += 1;
                continue;
            }
            let start = match self.start(id) {
                Ok(Some(start)) => start,
                Ok(None) | Err(UnknownReason::Io) => {
                    listed.unreadable += 1;
                    continue;
                }
                Err(_) => {
                    listed.oversize += 1;
                    continue;
                }
            };
            let matches = start.run_id == run_id
                && (wanted.contains(start.call_id.as_str())
                    || start
                        .parent_call_id
                        .as_deref()
                        .is_some_and(|parent| wanted.contains(parent)));
            if !matches || listed.truncated {
                continue;
            }
            let state = self.state(id);
            if state
                == (State::Unknown {
                    reason: UnknownReason::Oversize,
                })
            {
                listed.oversize += 1;
            }
            let entry = ListEntry {
                id: id.to_owned(),
                tool: start.tool,
                call_id: start.call_id,
                parent_call_id: start.parent_call_id,
                state: state.summary(),
            };
            bytes += serde_json::to_vec(&entry).map_or(MAX_LIST_BYTES, |json| json.len() + 1);
            if listed.entries.len() == MAX_LIST_ENTRIES || bytes > MAX_LIST_BYTES {
                listed.truncated = true;
                continue;
            }
            listed.entries.push(entry);
        }
        listed.complete = present
            && id_ok
            && listed.unreadable == 0
            && listed.orphans == 0
            && listed.oversize == 0
            && listed.scan_errors == 0
            && !listed.truncated;
        listed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ExecFrame, MAX_FRAME, encode};

    #[test]
    fn t02_a_result_that_escaping_inflates_over_the_record_limit_becomes_a_fixed_error() {
        let root = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(root.path());
        ledger.open("instance").unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        // Six bytes of JSON for every byte of content.
        let mut result = WireResult {
            content: "\u{1}".repeat(MAX_RESULT_RECORD / 6 + 1),
            is_error: false,
            images: Vec::new(),
            detail: None,
            whole_text: None,
        };
        let record = result_record(&id, &mut result).unwrap();
        ledger.write_result(&id, &record).unwrap();
        assert_eq!(result, WireResult::error(OVERSIZE_RESULT));
        let recorded = read_record(&ledger.record(&id, "result"), MAX_RESULT_RECORD);
        assert!(matches!(recorded, ReadRecord::Bytes(_)));

        // The largest record still fits in a frame.
        let mut largest = WireResult::error("\"".repeat(MAX_RESULT_RECORD / 2 - 200));
        let record = result_record(&id, &mut largest).unwrap();
        ledger.write_result(&id, &record).unwrap();
        assert_ne!(largest.content, OVERSIZE_RESULT);
        let frame = encode(&ExecFrame::State {
            req: u64::MAX,
            id,
            state: State::Stopping {
                result: Some(largest),
            },
        })
        .unwrap();
        assert!(frame.len() <= MAX_FRAME);
    }
}
