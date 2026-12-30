//! Stop evidence for a run's last launched SDK tree (ADR 0048): a non-secret record of the
//! process tree the run's last logical launch started, and a judgement of whether that tree is
//! gone, which a later recovery can lean on.
//!
//! The record is `runs/<run>/launch.json`, a file of its own (it is not part of the run's
//! binding, so the binding's token and everything that compares it stay as they are). It is
//! written by two paths only: `launch_session` (a logical launch, its second attempt included)
//! and the check of a changed credential (`prove_again`). A launch writes `launching` before
//! anything is spawned, and `recorded` (the tree taken right after the launch succeeded) or
//! `capture_failed` once it did. A launch that fails writes only what its own start counted
//! (see [`finish_failed`]): with nothing spawned, what the marker replaced is put back; with
//! the tree of every attempt confirmed gone, the last tree is `recorded`. Nothing is rolled
//! back by guessing: any other failure, a cancellation or a crash leaves `launching`, which is
//! never evidence.
//!
//! [`judge`] reads only the file and looks at the recorded processes again; it never reads a
//! holder, a binding or an in-core table, and never changes anything.
//!
//! # What the evidence is, and is not
//!
//! - It is the result of looking again at the tree of the launch that marked last, not a
//!   permission to start recovering. The order of the markers is not the order of the physical
//!   spawns (L1(e)): a launch that marked first can still spawn after one that marked later, and
//!   then only the later one's tree is recorded. A caller that recovers must itself exclude
//!   every launch still in progress for the run: this module offers no way to ask.
//! - Trees of earlier launches that were still retiring, failed to retire or were replaced at a
//!   summary boundary, and a spawn that was in flight when its launch was abandoned, are not in
//!   the record (L1(a)–(d)); the existing lifecycle (slot, `Busy`, retirement) is unchanged.
//! - A build before this one neither reads nor writes the file (L2): the evidence is meaningful
//!   only if every launch after the last write of the file ran on a build that writes it.
//! - Exclusion across processes relies on ADR 0045 single-instance per config dir; cores with
//!   different config dirs sharing one state base never own the same run, barring a run-dir
//!   digest collision. That is an operational precondition, not something the lock guarantees
//!   (L3). The launch IDs below are only compared for equality; they are neither a shared
//!   generation nor a lease.
//! - On Linux the look is at the process table of the PID namespace the record was taken in
//!   (the recorded PIDs and start times are values of that table). A core that judges from
//!   another PID namespace must not use the evidence to permit stopping the whole run (L7).

use std::{
    collections::HashMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use serde::{Deserialize, Serialize};

use super::{
    hub,
    intent::{IntentRefusal, Proc, TreeRecord, confirm_gone},
    session::{HostProc, ProcId, ProcSource},
    store::RunDir,
};

pub(super) mod hold;
#[cfg(feature = "live-test-endpoints")]
pub use hold::{
    IdentityRecord, StopHoldView, fail_next_identity_read_for_tests, refuse_stop_for_tests,
    stop_hold_for_tests,
};
pub use hold::{
    STOP_UNCONFIRMED_TAG, STOP_UNREADABLE_TAG, current_refusal, grant_continue, held_restart,
};

pub(super) const LAUNCH_FILE: &str = "launch.json";
const FORMAT: u32 = 1;
/// A record is a few hundred bytes; a file beyond this is not one this module wrote.
const MAX_RECORD_BYTES: u64 = 1 << 20;
/// The highest PID the kernel can hand out: Linux's `PID_MAX_LIMIT` on 64 bit is 2^22 and
/// allocated PIDs are below `pid_max`; XNU's `PID_MAX`. Kernel constants, assumed.
const LINUX_PID_CAP: u32 = 4_194_303;
const MACOS_PID_CAP: u32 = 99_999;

/// The error of a launch or a check whose record can be neither written nor removed: nothing is
/// spawned for it.
pub(super) const RECORD_REFUSED: &str =
    "the run's launch record can be neither written nor removed";

// ---------------------------------------------------------------------------------------------
// The stored form
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Launching,
    Recorded,
    CaptureFailed,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredRecord {
    format: u32,
    run_id: String,
    launch: String,
    state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree: Option<StoredTree>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredTree {
    root: StoredProc,
    #[serde(skip_serializing_if = "Option::is_none")]
    init: Option<StoredProc>,
    members: Vec<StoredProc>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProc {
    pid: u32,
    start: u64,
}

impl From<Proc> for StoredProc {
    fn from(proc: Proc) -> Self {
        Self {
            pid: proc.pid,
            start: proc.start,
        }
    }
}

impl From<StoredProc> for Proc {
    fn from(proc: StoredProc) -> Self {
        Self {
            pid: proc.pid,
            start: proc.start,
        }
    }
}

fn stored_tree(tree: &TreeRecord) -> Option<StoredTree> {
    Some(StoredTree {
        root: tree.root?.into(),
        init: tree.init.map(Into::into),
        members: tree.members.iter().copied().map(Into::into).collect(),
    })
}

/// A record that passed every read-time check (see [`read_stored`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stored {
    pub run_id: String,
    pub launch: String,
    pub state: State,
    pub tree: Option<TreeRecord>,
}

/// Why bytes are not a record this module could have written. Layered in the order of the
/// checks, so that a test can tell which one refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Unreadable {
    /// Not JSON, or not the JSON shape of a record (an array where an object belongs, a
    /// `null`, a state that is not one of the defined strings).
    Shape,
    /// An unknown or duplicated key, a missing key or a value of the wrong type.
    Type,
    /// Another format.
    Format,
    /// A launch ID that [`new_launch_id`] cannot have produced.
    LaunchId,
    /// A tree no genuine pin can be (see [`valid`]), or a tree that does not go with the state.
    Tree,
}

/// Reads a record. The one reader of the file: the judgement, `mark_check` and the
/// compare-and-set of a final write all go through it, in this order of checks:
///
/// 1. the **shape**: the bytes are a JSON object; `state` is one of the defined strings; `tree`,
///    `root` and `init` (if the key is there) are objects and `members` an array of objects.
///    Serde derives accept an array for a struct and `{"recorded":null}` for a unit variant, and
///    `null` for an optional field, so the typed parse alone does not prove the shape;
/// 2. the **types**: the same bytes as a [`StoredRecord`]: every level refuses an unknown key and
///    a repeated one (parsing through `Value` first would let the last duplicate win);
/// 3. the **format** and the **launch ID**'s form;
/// 4. the **tree** ([`valid`]), which is there for `recorded` and only then.
pub(super) fn read_stored(bytes: &[u8]) -> Result<Stored, Unreadable> {
    let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| Unreadable::Shape)?;
    if !shape_is_record(&value) {
        return Err(Unreadable::Shape);
    }
    let record: StoredRecord = serde_json::from_slice(bytes).map_err(|_| Unreadable::Type)?;
    if record.format != FORMAT {
        return Err(Unreadable::Format);
    }
    if !is_launch_id(&record.launch) {
        return Err(Unreadable::LaunchId);
    }
    let tree = match (record.state, record.tree) {
        (State::Recorded, Some(tree)) => {
            let tree = TreeRecord {
                root: Some(tree.root.into()),
                init: tree.init.map(Into::into),
                members: tree.members.into_iter().map(Into::into).collect(),
            };
            if !valid(&tree, cfg!(target_os = "macos")) {
                return Err(Unreadable::Tree);
            }
            Some(tree)
        }
        (State::Launching | State::CaptureFailed, None) => None,
        _ => return Err(Unreadable::Tree),
    };
    Ok(Stored {
        run_id: record.run_id,
        launch: record.launch,
        state: record.state,
        tree,
    })
}

fn shape_is_record(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    let Value::Object(record) = value else {
        return false;
    };
    let defined = matches!(
        record.get("state"),
        Some(Value::String(state)) if matches!(state.as_str(), "launching" | "recorded" | "capture_failed")
    );
    if !defined {
        return false;
    }
    let Some(tree) = record.get("tree") else {
        return true;
    };
    let Value::Object(tree) = tree else {
        return false;
    };
    let is_object = |value: Option<&Value>| value.is_none_or(Value::is_object);
    is_object(tree.get("root"))
        && is_object(tree.get("init"))
        && match tree.get("members") {
            None => true,
            Some(Value::Array(members)) => members.iter().all(Value::is_object),
            Some(_) => false,
        }
}

/// A launch ID is `uuid::Uuid::new_v4().simple()`: 32 lowercase hex digits, the version (13th
/// digit) `4` and the variant (17th digit) `8`, `9`, `a` or `b`. `Uuid::parse_str` is not used:
/// it also takes uppercase digits and hyphens.
fn is_launch_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 32
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && bytes[12] == b'4'
        && matches!(bytes[16], b'8' | b'9' | b'a' | b'b')
}

fn new_launch_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Whether a tree could have been produced by a genuine pin on this platform: the one rule of
/// the writer (a pin that fails it is `capture_failed`) and of the reader (a record that fails
/// it is invalid, whatever the processes look like now). `macos` is a parameter so that both
/// branches are tested on any platform. A guard against a record no pin can produce, not against
/// tampering.
///
/// - V1′: every process has a start time of at least 1 and a PID in `2..=cap` (PID 1 and 0 are
///   never the bridge or anything below it);
/// - V2: Linux has an init (a child of the root, so another process than the root); macOS has
///   none;
/// - V3: the members are strictly ascending by (PID, start) and hold the root and the init;
/// - V5 (Linux): the init, a child of the root, did not start before it.
pub(super) fn valid(tree: &TreeRecord, macos: bool) -> bool {
    let Some(root) = tree.root else {
        return false;
    };
    let cap = if macos { MACOS_PID_CAP } else { LINUX_PID_CAP };
    let plausible = |proc: &Proc| proc.start >= 1 && (2..=cap).contains(&proc.pid);
    if !plausible(&root) || !tree.init.iter().all(plausible) || !tree.members.iter().all(plausible)
    {
        return false;
    }
    if macos {
        if tree.init.is_some() {
            return false;
        }
    } else {
        let Some(init) = tree.init else {
            return false;
        };
        if init.pid == root.pid || init.start < root.start {
            return false;
        }
    }
    let ascending = tree
        .members
        .windows(2)
        .all(|pair| (pair[0].pid, pair[0].start) < (pair[1].pid, pair[1].start));
    ascending
        && tree.members.contains(&root)
        && tree.init.is_none_or(|init| tree.members.contains(&init))
}

// ---------------------------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------------------------

/// What a write or a removal of `launch.json` achieved. Only `Durable` counts as written or
/// removed; `Visible` (the rename or the unlink happened, the directory's sync did not) may
/// differ from what the disk keeps after a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Done {
    Durable,
    Visible,
    Failed,
}

/// Tmp, write, sync, rename, sync of the directory.
fn publish(dir: &Path, run_id: &str, ticket: &str, n: u32, record: &StoredRecord) -> Done {
    let fault = hooks::next_fault(run_id);
    let tmp = dir.join(format!("{LAUNCH_FILE}.{ticket}.{n}.tmp"));
    let write = || -> std::io::Result<()> {
        if fault == RecordFault::Io {
            return Err(std::io::Error::other("an injected write failure"));
        }
        let bytes = serde_json::to_vec_pretty(record).map_err(std::io::Error::other)?;
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, dir.join(LAUNCH_FILE))
    };
    if let Err(error) = write() {
        let _ = std::fs::remove_file(&tmp);
        tracing::warn!(run_id, %error, "the launch record could not be written");
        return Done::Failed;
    }
    sync_dir(dir, fault)
}

/// Unlink, then sync of the directory. A file that is not there is removed.
fn unpublish(dir: &Path, run_id: &str) -> Done {
    let fault = hooks::next_fault(run_id);
    let unlinked = if fault == RecordFault::Io {
        Err(std::io::Error::other("an injected removal failure"))
    } else {
        match std::fs::remove_file(dir.join(LAUNCH_FILE)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    };
    if let Err(error) = unlinked {
        tracing::warn!(run_id, %error, "the launch record could not be removed");
        return Done::Failed;
    }
    sync_dir(dir, fault)
}

/// Only a successful sync of the directory makes a write or a removal durable. A directory that
/// cannot be opened (a missing one included) proves nothing, so it is never `Durable`. A file that
/// is not there counts as removed only after this sync succeeded.
fn sync_dir(dir: &Path, fault: RecordFault) -> Done {
    if fault == RecordFault::DirSync {
        return Done::Visible;
    }
    match std::fs::File::open(dir) {
        Ok(handle) if handle.sync_all().is_ok() => Done::Durable,
        _ => Done::Visible,
    }
}

/// What the file holds.
enum Found {
    Absent,
    /// Not a regular file, not readable, or not a record of this run.
    Invalid,
    Valid(Stored),
}

/// `helper` reads (under the lock, for an ownership decision) go through the test hook; the
/// judgement does not.
fn load(dir: &Path, run_id: &str, helper: bool) -> Found {
    if helper && hooks::read_fails(run_id) {
        return Found::Invalid;
    }
    let path = dir.join(LAUNCH_FILE);
    match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Found::Absent,
        Err(_) => return Found::Invalid,
        Ok(meta) if !meta.is_file() || meta.len() > MAX_RECORD_BYTES => return Found::Invalid,
        Ok(_) => {}
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Found::Absent,
        Err(_) => return Found::Invalid,
    };
    match read_stored(&bytes) {
        Ok(stored) if stored.run_id == run_id => Found::Valid(stored),
        _ => Found::Invalid,
    }
}

// ---------------------------------------------------------------------------------------------
// Writers: one lock, four helpers
// ---------------------------------------------------------------------------------------------

/// The launch each run has in flight in this process: the one that marked last and has not
/// finished or been dropped. Equality is all it is used for. It is not persisted (a restart
/// starts empty, and a final write that was pending dies with the process), and it orders
/// nothing across processes (L3).
static RECORDS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

fn records() -> MutexGuard<'static, Option<HashMap<String, String>>> {
    RECORDS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn open<'a>(
    guard: &'a mut MutexGuard<'static, Option<HashMap<String, String>>>,
) -> &'a mut HashMap<String, String> {
    guard.get_or_insert_with(HashMap::new)
}

fn release(run_id: &str, id: &str) {
    let mut guard = records();
    let open = open(&mut guard);
    if open.get(run_id).is_some_and(|current| current == id) {
        open.remove(run_id);
    }
}

/// The record's refusal: it can be neither written nor removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("{RECORD_REFUSED}")]
pub(super) struct RecordRefused;

/// What a marker left on the disk, which the final write must still find.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Expect {
    /// `launching{id}` was written.
    Marked,
    /// The file was removed (the marker could not be written).
    Cleared,
}

/// What the file held when the marker replaced it.
#[derive(Debug)]
enum Prior {
    Absent,
    Valid(Stored),
    /// Not a record of this run: it is not put back.
    Unreadable,
}

/// A launch's claim on its run's record: what it needs to write the final state, and only if
/// nothing marked after it. Dropping it without a final write gives the claim up and does no I/O.
#[derive(Debug)]
pub(super) struct Ticket {
    run_id: String,
    dir: PathBuf,
    id: String,
    expect: Expect,
    prior: Prior,
    done: bool,
}

impl Ticket {
    #[cfg(test)]
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    #[cfg(test)]
    pub(super) const fn expect(&self) -> Expect {
        self.expect
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.done {
            release(&self.run_id, &self.id);
        }
    }
}

/// The claim of a check that removed a record it could not attribute: it writes nothing, but it
/// is the run's launch in flight, so that an earlier launch's final write is refused.
#[derive(Debug)]
pub(super) struct OpenGuard {
    run_id: String,
    id: String,
}

impl Drop for OpenGuard {
    fn drop(&mut self) {
        release(&self.run_id, &self.id);
    }
}

fn launching(run_id: &str, id: &str) -> StoredRecord {
    StoredRecord {
        format: FORMAT,
        run_id: run_id.to_owned(),
        launch: id.to_owned(),
        state: State::Launching,
        tree: None,
    }
}

/// With the lock held: claims the run for a new ID and writes its marker, or removes the file.
fn begin(
    guard: &mut MutexGuard<'static, Option<HashMap<String, String>>>,
    dir: &Path,
    run_id: &str,
) -> Result<Ticket, RecordRefused> {
    let id = new_launch_id();
    open(guard).insert(run_id.to_owned(), id.clone());
    let prior = match load(dir, run_id, false) {
        Found::Absent => Prior::Absent,
        Found::Valid(stored) => Prior::Valid(stored),
        Found::Invalid => Prior::Unreadable,
    };
    let expect = if publish(dir, run_id, &id, 0, &launching(run_id, &id)) == Done::Durable {
        Expect::Marked
    } else if unpublish(dir, run_id) == Done::Durable {
        Expect::Cleared
    } else {
        let open = open(guard);
        if open.get(run_id).is_some_and(|current| *current == id) {
            open.remove(run_id);
        }
        return Err(RecordRefused);
    };
    Ok(Ticket {
        run_id: run_id.to_owned(),
        dir: dir.to_owned(),
        id,
        expect,
        prior,
        done: false,
    })
}

/// Marks a logical launch: before anything of it is spawned, `launching{id}` is on the disk or
/// the file is removed (a durable write, else a durable removal). A launch whose marker can
/// be neither is refused, and nothing is spawned for it. A mark ends every earlier ticket of the
/// run: their final writes are refused.
///
/// # Errors
/// The file could neither be written nor removed.
pub(super) fn mark(dir: &RunDir, run_id: &str) -> Result<Ticket, RecordRefused> {
    let mut guard = records();
    // A launch entry voids the run's refusal number whatever its marker comes to.
    hold::invalidate(run_id);
    begin(&mut guard, &dir.0, run_id)
}

/// What a launch needs for the check of a changed credential and for the final write: whose it
/// is, and the tree it took right after it succeeded (`None`: it could not be taken whole).
#[derive(Debug, Clone)]
pub(super) struct Launched {
    pub(super) run_id: String,
    dir: PathBuf,
    id: String,
    pin: Option<TreeRecord>,
}

impl Launched {
    pub(super) fn new(
        dir: &RunDir,
        run_id: &str,
        ticket: &Ticket,
        pin: Option<TreeRecord>,
    ) -> Self {
        Self {
            run_id: run_id.to_owned(),
            dir: dir.0.clone(),
            id: ticket.id.clone(),
            pin,
        }
    }
}

/// The one snapshot a launch's records are written from: the tree as taken right after the
/// launch succeeded, and only if a genuine pin could have produced it. A tree that was taken
/// later is never used.
pub(super) fn launch_pin(
    run_id: &str,
    taken: Option<(ProcId, Option<ProcId>, Vec<ProcId>)>,
) -> Option<TreeRecord> {
    if hooks::capture_fails(run_id) {
        return None;
    }
    let tree = TreeRecord::of(taken);
    valid(&tree, cfg!(target_os = "macos")).then_some(tree)
}

/// What a final write came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Finished {
    Written(Done),
    /// Another launch marked after this one, or the file is no longer what its marker left: the
    /// file is not changed.
    Superseded,
}

/// With the lock held: whether the ticket's launch still holds the run and the file is what its
/// marker left. When not, nothing may be written, and a claim that still stands is given up.
fn claim_unchanged(
    guard: &mut MutexGuard<'static, Option<HashMap<String, String>>>,
    ticket: &Ticket,
) -> bool {
    let mine = open(guard)
        .get(&ticket.run_id)
        .is_some_and(|current| *current == ticket.id);
    let unchanged = mine
        && match (load(&ticket.dir, &ticket.run_id, true), ticket.expect) {
            (Found::Valid(stored), Expect::Marked) => {
                stored.state == State::Launching && stored.launch == ticket.id
            }
            (Found::Absent, Expect::Cleared) => true,
            _ => false,
        };
    if !unchanged {
        tracing::warn!(
            run_id = %ticket.run_id,
            "the launch record was replaced by a later launch or changed: this launch's final record is not written"
        );
        if mine {
            // The file changed under this launch's claim; no later launch holds the run, so the
            // claim is given up here (a ticket that is done does not release on drop).
            open(guard).remove(&ticket.run_id);
        }
    }
    unchanged
}

fn finish_as(ticket: Ticket, launch: &str, pin: Option<&TreeRecord>) -> Finished {
    let mut ticket = ticket;
    ticket.done = true;
    let mut guard = records();
    if !claim_unchanged(&mut guard, &ticket) {
        return Finished::Superseded;
    }
    let record = match pin.and_then(stored_tree) {
        Some(tree) => StoredRecord {
            format: FORMAT,
            run_id: ticket.run_id.clone(),
            launch: launch.to_owned(),
            state: State::Recorded,
            tree: Some(tree),
        },
        None => StoredRecord {
            format: FORMAT,
            run_id: ticket.run_id.clone(),
            launch: launch.to_owned(),
            state: State::CaptureFailed,
            tree: None,
        },
    };
    let done = publish(&ticket.dir, &ticket.run_id, &ticket.id, 1, &record);
    if done == Done::Failed {
        tracing::warn!(run_id = %ticket.run_id, "the launch record of a started session could not be written");
    }
    open(&mut guard).remove(&ticket.run_id);
    Finished::Written(done)
}

/// The final write of a launch: `recorded{id, pin}`, or `capture_failed{id}` when no valid pin
/// was taken, if this launch still holds the run and the file is what its marker left.
pub(super) fn finish(ticket: Ticket, pin: Option<&TreeRecord>) -> Finished {
    let launch = ticket.id.clone();
    finish_as(ticket, &launch, pin)
}

/// What a start that failed can prove about its processes, from what it counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StartEnd {
    /// No attempt got as far as creating a process.
    NothingSpawned,
    /// The tree of every attempt was confirmed gone; this is the last one, as retired.
    Gone(Option<(ProcId, Option<ProcId>, Vec<ProcId>)>),
    /// Something may still run.
    Unknown,
}

impl StartEnd {
    pub(super) const fn accounted_for(&self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

/// The final write of a launch that failed, if it still holds the run and the file is what its
/// marker left. With nothing spawned, what the marker replaced is put back (the file is removed
/// if there was none): whatever it proved, or did not prove, still holds. With every tree
/// confirmed gone, the last one is `recorded`.
///
/// `None` leaves the marker: something may still run, the last tree is none a genuine pin could
/// be, or what the marker replaced cannot be read.
pub(super) fn finish_failed(ticket: Ticket, end: StartEnd) -> Option<Finished> {
    match end {
        StartEnd::NothingSpawned => restore(ticket),
        StartEnd::Gone(taken) => {
            let tree = TreeRecord::of(taken);
            valid(&tree, cfg!(target_os = "macos")).then(|| finish(ticket, Some(&tree)))
        }
        StartEnd::Unknown => None,
    }
}

fn restore(ticket: Ticket) -> Option<Finished> {
    // Decided before the lock: an early return drops the ticket, which takes the lock.
    let prior = match &ticket.prior {
        Prior::Absent => None,
        Prior::Valid(stored) => Some(StoredRecord {
            format: FORMAT,
            run_id: stored.run_id.clone(),
            launch: stored.launch.clone(),
            state: stored.state,
            tree: stored.tree.as_ref().and_then(stored_tree),
        }),
        Prior::Unreadable => return None,
    };
    let mut ticket = ticket;
    ticket.done = true;
    let mut guard = records();
    if !claim_unchanged(&mut guard, &ticket) {
        return Some(Finished::Superseded);
    }
    let done = match prior {
        None => unpublish(&ticket.dir, &ticket.run_id),
        Some(record) => publish(&ticket.dir, &ticket.run_id, &ticket.id, 1, &record),
    };
    if done == Done::Failed {
        tracing::warn!(run_id = %ticket.run_id, "the launch record of a start that spawned nothing could not be put back");
    }
    open(&mut guard).remove(&ticket.run_id);
    Some(Finished::Written(done))
}

/// What the check of a changed credential found of the record before it started its tree.
#[derive(Debug)]
pub(super) enum CheckMark {
    /// A valid record of this very launch: the check marks over it and may write it back.
    Owned(Ticket),
    /// A valid record of another launch (a later one, or a check's own marker left by a check
    /// that did not finish): not changed, and nothing is written back.
    Skip,
    /// Nothing that can be attributed to this launch (no file, a read error, a record that fails
    /// a check, another run's): removed durably before the check starts, and nothing is written
    /// back.
    Unattributed(#[allow(dead_code)] OpenGuard),
}

/// Before the check of a changed credential starts its tree, for the launch `launched`: reads
/// the record, decides whose it is and marks or removes it, all with the lock held, so that no
/// other mark or final write falls between the reading and what is written or removed.
///
/// # Errors
/// An owned record could be neither marked nor removed, or an unattributable one could not be
/// removed durably.
pub(super) fn mark_check(launched: &Launched) -> Result<CheckMark, RecordRefused> {
    let mut guard = records();
    hold::invalidate(&launched.run_id);
    match load(&launched.dir, &launched.run_id, true) {
        Found::Valid(stored) if stored.launch == launched.id => {
            begin(&mut guard, &launched.dir, &launched.run_id).map(CheckMark::Owned)
        }
        Found::Valid(_) => Ok(CheckMark::Skip),
        Found::Absent | Found::Invalid => {
            let id = new_launch_id();
            open(&mut guard).insert(launched.run_id.clone(), id.clone());
            if unpublish(&launched.dir, &launched.run_id) != Done::Durable {
                let open = open(&mut guard);
                if open
                    .get(&launched.run_id)
                    .is_some_and(|current| *current == id)
                {
                    open.remove(&launched.run_id);
                }
                return Err(RecordRefused);
            }
            Ok(CheckMark::Unattributed(OpenGuard {
                run_id: launched.run_id.clone(),
                id,
            }))
        }
    }
}

/// After the check's tree was retired, or after a check that failed to start with nothing
/// spawned or every tree of it confirmed gone: writes the launch's own record back (its ID and
/// the tree it took when it started), only for an owned record whose claim still stands. Never
/// for an unattributed or skipped one, and never with a tree taken later.
pub(super) fn finish_check(mark: CheckMark, launched: &Launched) -> Option<Finished> {
    match mark {
        CheckMark::Owned(ticket) => Some(finish_as(ticket, &launched.id, launched.pin.as_ref())),
        CheckMark::Skip | CheckMark::Unattributed(_) => None,
    }
}

// ---------------------------------------------------------------------------------------------
// The judgement
// ---------------------------------------------------------------------------------------------

/// Why the old session is not confirmed stopped. A closed set: what is said of it never depends
/// on a path, a PID or an OS error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    NotRecorded,
    RecordInvalid,
    LaunchUnconfirmed,
    CaptureFailed,
    StillRunning,
    Unobservable,
}

impl StopCause {
    /// The word of the cause, as the diagnostic names it.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::NotRecorded => "not_recorded",
            Self::RecordInvalid => "record_invalid",
            Self::LaunchUnconfirmed => "launch_unconfirmed",
            Self::CaptureFailed => "capture_failed",
            Self::StillRunning => "still_running",
            Self::Unobservable => "unobservable",
        }
    }

    /// The fixed text of the cause.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::NotRecorded => {
                "No record of the run's last Claude Agent SDK launch is kept (it predates this build, or the run's directory was ended without it)."
            }
            Self::RecordInvalid => {
                "The record of the run's last Claude Agent SDK launch cannot be read, or it is not this run's."
            }
            Self::LaunchUnconfirmed => {
                "The run's last Claude Agent SDK launch was interrupted, failed or was cancelled before its process tree was recorded."
            }
            Self::CaptureFailed => {
                "The process tree of the run's last Claude Agent SDK session could not be taken whole when it started."
            }
            Self::StillRunning => {
                "Processes of the run's last Claude Agent SDK session are still running."
            }
            Self::Unobservable => {
                "Its processes cannot be observed: the process table cannot be read, or (macOS) the session's process group lost its leader while members may still run. evorch signals no process it cannot attribute."
            }
        }
    }
}

/// Positive evidence that the tree of the run's last recorded launch is gone. Opaque: it names
/// nothing a caller could act on. See the module docs for what it does not prove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopEvidence {
    tree: TreeRecord,
}

impl StopEvidence {
    #[cfg(test)]
    pub(super) const fn tree(&self) -> &TreeRecord {
        &self.tree
    }
}

/// The refusal to confirm that the old session stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopRefusal {
    cause: StopCause,
    log_detail: String,
}

impl StopRefusal {
    fn of(cause: StopCause) -> Self {
        Self {
            cause,
            log_detail: String::new(),
        }
    }

    #[must_use]
    pub const fn cause(&self) -> StopCause {
        self.cause
    }

    /// What the processes' observation said, for the log only (it can name PIDs and OS errors).
    #[must_use]
    pub fn detail_for_log(&self) -> &str {
        &self.log_detail
    }

    /// The diagnostic that tells the user why: the cause's word and fixed text only.
    #[must_use]
    pub fn diagnostic(&self, run_id: &str) -> event_bus::DiagnosticEvent {
        event_bus::DiagnosticEvent {
            source: "providers.claude_agent_sdk".into(),
            severity: event_bus::DiagnosticSeverity::Warning,
            code: event_bus::event::diagnostic_codes::PROVIDER_STOP_UNCONFIRMED.into(),
            detail: self.to_string(),
            run_id: Some(run_id.to_owned()),
            thread_id: None,
            call_id: None,
        }
    }
}

impl std::fmt::Display for StopRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cause={}: {} evorch cannot confirm that the old session stopped, so no new session is started for it.",
            self.cause.word(),
            self.cause.text()
        )
    }
}

impl std::error::Error for StopRefusal {}

/// Judges the record in `dir` against the processes `source` shows. Reads only; no holder,
/// binding or in-core table is consulted, and nothing is changed.
pub(super) fn judge(
    dir: &RunDir,
    run_id: &str,
    source: &dyn ProcSource,
) -> Result<StopEvidence, StopRefusal> {
    let stored = match load(&dir.0, run_id, false) {
        Found::Absent => return Err(StopRefusal::of(StopCause::NotRecorded)),
        Found::Invalid => return Err(StopRefusal::of(StopCause::RecordInvalid)),
        Found::Valid(stored) => stored,
    };
    match stored.state {
        State::Launching => Err(StopRefusal::of(StopCause::LaunchUnconfirmed)),
        State::CaptureFailed => Err(StopRefusal::of(StopCause::CaptureFailed)),
        State::Recorded => {
            let Some(tree) = stored.tree else {
                return Err(StopRefusal::of(StopCause::RecordInvalid));
            };
            match confirm_gone(source, &tree) {
                Ok(()) => Ok(StopEvidence { tree }),
                Err(IntentRefusal::TreeStillRunning(running)) => Err(StopRefusal {
                    cause: StopCause::StillRunning,
                    log_detail: format!("{} process(es) run", running.len()),
                }),
                Err(IntentRefusal::TreeUnobservable(why)) => Err(StopRefusal {
                    cause: StopCause::Unobservable,
                    log_detail: why,
                }),
                Err(_) => Err(StopRefusal::of(StopCause::RecordInvalid)),
            }
        }
    }
}

/// Whether the processes of the run's last recorded launch are confirmed gone, from the process
/// table of this host alone. `Err` is never "gone": a missing record, a launch whose tree was
/// not recorded, a process that runs and a table that cannot be read all refuse.
///
/// The judgement is of the tree the run's last *marking* launch recorded. It does not say that
/// no other tree of the run runs (the order of the markers is not the order of the spawns, and
/// the trees of launches that were retiring or replaced are not in the record), and it is not a
/// permission to recover: whoever recovers must itself exclude every launch still in progress
/// for the run. On Linux it is meaningful only against the PID namespace the record was taken
/// in; from another one it must not be used as a permission to stop the run.
///
/// # Errors
/// See [`StopRefusal`].
pub fn confirm_stopped(run_id: &str) -> Result<StopEvidence, StopRefusal> {
    let Some(host) = hub::host_services() else {
        return Err(StopRefusal::of(StopCause::NotRecorded));
    };
    judge(&host.run_dir(run_id), run_id, &HostProc)
}

// ---------------------------------------------------------------------------------------------
// Test hooks
// ---------------------------------------------------------------------------------------------

/// What an injected fault does to the next write or removal of a run's record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "live-test-endpoints"), allow(dead_code))]
pub enum RecordFault {
    /// Nothing: the operation runs.
    None,
    /// The write or the unlink fails.
    Io,
    /// The rename or the unlink happened, and the sync of the directory fails.
    DirSync,
}

#[cfg(feature = "live-test-endpoints")]
mod hooks {
    use std::{
        collections::{HashMap, HashSet, VecDeque},
        sync::{Arc, Mutex, PoisonError},
    };

    use super::RecordFault;

    static FAULTS: Mutex<Option<HashMap<String, VecDeque<RecordFault>>>> = Mutex::new(None);
    static READ_FAILS: Mutex<Option<HashSet<String>>> = Mutex::new(None);
    static CAPTURE_FAILS: Mutex<Option<HashSet<String>>> = Mutex::new(None);

    pub(super) fn next_fault(run_id: &str) -> RecordFault {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .and_then(|faults| faults.get_mut(run_id))
            .and_then(VecDeque::pop_front)
            .unwrap_or(RecordFault::None)
    }

    pub(super) fn read_fails(run_id: &str) -> bool {
        READ_FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .is_some_and(|runs| runs.remove(run_id))
    }

    pub(super) fn capture_fails(run_id: &str) -> bool {
        CAPTURE_FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .is_some_and(|runs| runs.remove(run_id))
    }

    pub(super) fn script(run_id: &str, faults: Vec<RecordFault>) {
        FAULTS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashMap::new)
            .insert(run_id.to_owned(), faults.into());
    }

    pub(super) fn fail_read(run_id: &str) {
        READ_FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashSet::new)
            .insert(run_id.to_owned());
    }

    pub(super) fn fail_capture(run_id: &str) {
        CAPTURE_FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashSet::new)
            .insert(run_id.to_owned());
    }

    /// Holds every launch of this process twice: just before its final write, and just after it.
    pub struct RecordHold {
        pub(super) reached: tokio::sync::Notify,
        pub(super) go: tokio::sync::watch::Sender<bool>,
        pub(super) finished: tokio::sync::Notify,
        pub(super) go_after: tokio::sync::watch::Sender<bool>,
    }

    impl RecordHold {
        /// Resolves once a launch is held before its final write.
        pub async fn reached(&self) {
            self.reached.notified().await;
        }

        /// Lets every launch held before its final write go on.
        pub fn release(&self) {
            self.go.send_replace(true);
        }

        /// Resolves once a launch is held after its final write.
        pub async fn finished(&self) {
            self.finished.notified().await;
        }

        /// Lets every launch held after its final write go on.
        pub fn release_after(&self) {
            self.go_after.send_replace(true);
        }
    }

    static RECORD_HOLD: Mutex<Option<Arc<RecordHold>>> = Mutex::new(None);

    pub(super) fn install(hold: bool) -> Option<Arc<RecordHold>> {
        let installed = hold.then(|| {
            Arc::new(RecordHold {
                reached: tokio::sync::Notify::new(),
                go: tokio::sync::watch::channel(false).0,
                finished: tokio::sync::Notify::new(),
                go_after: tokio::sync::watch::channel(false).0,
            })
        });
        *RECORD_HOLD.lock().unwrap_or_else(PoisonError::into_inner) = installed.clone();
        installed
    }

    pub(super) fn installed() -> Option<Arc<RecordHold>> {
        RECORD_HOLD
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[cfg(not(feature = "live-test-endpoints"))]
mod hooks {
    use super::RecordFault;

    pub(super) const fn next_fault(_: &str) -> RecordFault {
        RecordFault::None
    }

    pub(super) const fn read_fails(_: &str) -> bool {
        false
    }

    pub(super) const fn capture_fails(_: &str) -> bool {
        false
    }
}

#[cfg(feature = "live-test-endpoints")]
pub use hooks::RecordHold;

/// Scripts the faults of `run_id`'s next writes and removals of its launch record, one per
/// operation in order (an operation after the script runs normally). Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn script_launch_record_faults_for_tests(run_id: &str, faults: Vec<RecordFault>) {
    hooks::script(run_id, faults);
}

/// Makes the next read of `run_id`'s launch record by a writer's helper fail once. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_next_record_read_for_tests(run_id: &str) {
    hooks::fail_read(run_id);
}

/// Makes the next launch of `run_id` take an empty snapshot of its tree (the tree the watch
/// holds is untouched). Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_tree_capture_for_tests(run_id: &str) {
    hooks::fail_capture(run_id);
}

/// Installs the hold ([`RecordHold`]), or removes it with `false`. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn hold_launch_records_for_tests(hold: bool) -> Option<std::sync::Arc<RecordHold>> {
    hooks::install(hold)
}

#[cfg(feature = "live-test-endpoints")]
pub(super) async fn wait_before_final_write_for_tests() {
    if let Some(hold) = hooks::installed() {
        let mut go = hold.go.subscribe();
        hold.reached.notify_one();
        let _ = go.wait_for(|go| *go).await;
    }
}

#[cfg(feature = "live-test-endpoints")]
pub(super) async fn wait_after_final_write_for_tests() {
    if let Some(hold) = hooks::installed() {
        let mut go = hold.go_after.subscribe();
        hold.finished.notify_one();
        let _ = go.wait_for(|go| *go).await;
    }
}

#[cfg(test)]
mod tests;
