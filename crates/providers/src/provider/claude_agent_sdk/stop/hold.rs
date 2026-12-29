//! The refusal of an unconfirmed stop and the one-time confirmation that can lift it, all in
//! memory (ADR 0048, recovery PR C).
//!
//! A restart summary refused because the old session's tree is not confirmed stopped leaves a
//! *hold* on the run: the number of that refusal, the identity of the two records the refusal
//! was made on (`launch.json` and `binding.json`), the facts the refused summary carried, and
//! the digest of the binding those facts were verified against. Nothing is written for it. While
//! a hold stands, the end of the run's terminal phase removes nothing (see `hub::end_dir`), so
//! the records a retry needs are still there; the hold goes with the run's deletion, with a
//! spawn that succeeded, or with the core.
//!
//! An explicit Continue (ContinueChat) that the user made after reading the refusal may *grant* the number it
//! observed. A grant lifts the refusal once, and only while both records are still byte for byte
//! what the refusal was made on (an `Absent` record equals an `Absent` one; one that cannot be
//! read is never equal to anything, itself included). Every launch entry (`mark`, `mark_check`)
//! voids the grant; a stop that is seen still running outranks any grant. A void number is never
//! restored: the next refusal has the next number.
//!
//! Lock order: `RECORDS` (see the parent module) first, then `HOLDS`, which is a leaf that no
//! I/O and nothing else happens under.

use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use sha2::{Digest, Sha256};

use super::{LAUNCH_FILE, MAX_RECORD_BYTES, StopCause, StopEvidence, StopRefusal, records};
use crate::{
    provider::claude_agent_sdk::{
        hub,
        store::{BINDING_FILE, RunDir, Seen},
    },
    sdk_boundary::BoundaryFact,
};

/// The tag of a refusal the user can lift with Continue (ContinueChat) once the processes are gone.
pub const STOP_UNCONFIRMED_TAG: &str = "[stop_unconfirmed:";
/// The tag of a refusal made while a record could not be read: Continue (ContinueChat) cannot lift it.
pub const STOP_UNREADABLE_TAG: &str = "[stop_unconfirmed_unreadable:";

/// A SHA-256 digest.
pub(in crate::provider::claude_agent_sdk) type Digest32 = [u8; 32];

/// What one of the two records was when it was looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Identity {
    /// There is no such entry.
    Absent,
    /// A regular file of these bytes (whether or not they parse).
    Digest(Digest32),
    /// Anything else: not a regular file, too large, unreadable, or a read that failed.
    Unconfirmable,
}

impl Identity {
    /// Two identities are the same only if both are `Absent`, or both digest the same bytes.
    /// `Unconfirmable` is never the same, not even as itself.
    pub(super) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Absent, Self::Absent) => true,
            (Self::Digest(a), Self::Digest(b)) => a == b,
            _ => false,
        }
    }

    const fn unconfirmable(&self) -> bool {
        matches!(self, Self::Unconfirmable)
    }
}

/// The two records a hold is made on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IdentityRecord {
    /// `launch.json`.
    Launch,
    /// `binding.json`.
    Binding,
}

struct Hold {
    refusal: u64,
    launch: Identity,
    binding: Identity,
    /// The digest of the binding bytes `verify_record` verified for the refused summary; `None`
    /// when no binding was there.
    verified: Option<Digest32>,
    /// The restart, seal and completed-batch facts of the refused summary.
    facts: Vec<BoundaryFact>,
    granted: Option<u64>,
    spent: bool,
}

impl Hold {
    /// A grant that lifts this refusal now: it is for this number, unspent, and both records are
    /// what the refusal was made on.
    fn valid(&self, launch: &Identity, binding: &Identity) -> bool {
        self.granted == Some(self.refusal)
            && !self.spent
            && self.launch.same(launch)
            && self.binding.same(binding)
    }

    /// The number is void for good. The hold itself stays.
    const fn spend(&mut self) {
        self.granted = None;
        self.spent = true;
    }
}

type Holds = Option<HashMap<String, Hold>>;

static HOLDS: Mutex<Holds> = Mutex::new(None);
/// Unique within the process; compared for equality only.
static NEXT: AtomicU64 = AtomicU64::new(1);

fn holds() -> MutexGuard<'static, Holds> {
    HOLDS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sha(bytes: &[u8]) -> Digest32 {
    Sha256::digest(bytes).into()
}

/// Looks at one record. Unlike the judgement of the stop evidence this read is not scripted by
/// the record fault hooks, and a read of `binding.json` has no size limit (as `RunDir::read`).
fn identity_of(dir: &RunDir, run_id: &str, record: IdentityRecord) -> Identity {
    if hooks::take(run_id, record) {
        return Identity::Unconfirmable;
    }
    let (name, cap) = match record {
        IdentityRecord::Launch => (LAUNCH_FILE, Some(MAX_RECORD_BYTES)),
        IdentityRecord::Binding => (BINDING_FILE, None),
    };
    let path: &Path = &dir.0.join(name);
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Identity::Absent,
        Err(_) => return Identity::Unconfirmable,
        Ok(meta) if !meta.is_file() || cap.is_some_and(|cap| meta.len() > cap) => {
            return Identity::Unconfirmable;
        }
        Ok(_) => {}
    }
    match std::fs::read(path) {
        Ok(bytes) => Identity::Digest(sha(&bytes)),
        Err(_) => Identity::Unconfirmable,
    }
}

const fn is_restart(fact: &BoundaryFact) -> bool {
    matches!(fact, BoundaryFact::Planned(_) | BoundaryFact::Cold(_))
}

/// What a hold keeps of a refused summary's facts: the restart that found the run, the seal of
/// its tool wait and its completed batch. An unactivated restore is never kept (the probe of the
/// runtime asks for it again), nor is the compaction the summary brings.
fn kept(facts: &[BoundaryFact]) -> Vec<BoundaryFact> {
    facts
        .iter()
        .filter(|fact| {
            is_restart(fact)
                || matches!(
                    fact,
                    BoundaryFact::Seal { .. } | BoundaryFact::CompletedBatch { .. }
                )
        })
        .cloned()
        .collect()
}

/// The refusal number of the hold on `run_id`, if there is one.
#[must_use]
pub fn current_refusal(run_id: &str) -> Option<u64> {
    holds().as_ref()?.get(run_id).map(|hold| hold.refusal)
}

/// Whether a hold stands on `run_id`: the end of a terminal run then removes nothing.
pub(in crate::provider::claude_agent_sdk) fn retains(run_id: &str) -> bool {
    holds()
        .as_ref()
        .is_some_and(|holds| holds.contains_key(run_id))
}

/// The hold's number and the digest of the binding it was verified against, when this stage is a
/// retry of the refusal it holds: the hold keeps facts and the boundary's restart is equal to
/// the one the hold kept. A boundary with no restart activation (`unactivated`) has none to keep,
/// so its retry is the one whose only kept fact is the same completed batch. No I/O.
pub(in crate::provider::claude_agent_sdk) fn held_retry(
    run_id: &str,
    facts: &[BoundaryFact],
    unactivated: bool,
) -> Option<(u64, Digest32)> {
    let table = holds();
    let hold = table.as_ref()?.get(run_id)?;
    let verified = hold.verified?;
    let held = hold.facts.iter().find(|fact| is_restart(fact));
    let now = facts.iter().find(|fact| is_restart(fact));
    let same = match (held, now) {
        (Some(held), Some(now)) => held == now,
        (None, None) if unactivated => matches!(
            (hold.facts.as_slice(), facts),
            (
                [held @ BoundaryFact::CompletedBatch { .. }],
                [now @ BoundaryFact::CompletedBatch { .. }],
            ) if held == now
        ),
        _ => false,
    };
    same.then_some((hold.refusal, verified))
}

/// A retry read the binding: if it is not the one the hold's facts were verified against (or it
/// could not be read, or is gone) the number `n` is void. Called right after the read, before
/// any check that can return early. A hold that is no longer `n` is left alone.
pub(in crate::provider::claude_agent_sdk) fn check_verified(run_id: &str, n: u64, seen: &Seen) {
    let mut table = holds();
    let Some(hold) = table.as_mut().and_then(|holds| holds.get_mut(run_id)) else {
        return;
    };
    if hold.refusal != n {
        return;
    }
    match (seen, hold.verified) {
        (Seen::Bytes(digest), Some(verified)) if *digest == verified => {}
        _ => hold.spend(),
    }
}

/// What a restart summary's stop judgement comes to.
pub(in crate::provider::claude_agent_sdk) enum Verdict {
    Pass,
    Refuse(Refused),
}

/// A refusal: why, and whether a record could not be read (then Continue (ContinueChat) cannot lift it).
pub(in crate::provider::claude_agent_sdk) struct Refused {
    pub refusal: StopRefusal,
    pub unreadable: bool,
}

/// Decides a restart summary at the entry of its stage from `judged` (the judgement of the
/// stop evidence, made by the caller outside every lock), the facts it carries and the digest
/// of the binding it verified.
///
/// - While a hold stands, both records are looked at, and a hold whose records differ from the
///   ones it was made on is void whatever the judgement said (a launch that fails before its
///   marker must not leave an old grant usable on a record that came back).
/// - Positive evidence passes. A stop seen still running refuses, with a new number, grant or
///   not. Any other refusal passes once, if the hold's grant is valid, and otherwise refuses
///   with a new number: the facts, the verified digest and the identities are taken again.
pub(in crate::provider::claude_agent_sdk) fn decide(
    dir: &RunDir,
    run_id: &str,
    judged: Result<StopEvidence, StopRefusal>,
    facts: &[BoundaryFact],
    verified: Option<Digest32>,
) -> Verdict {
    if judged.is_ok() && !retains(run_id) {
        return Verdict::Pass;
    }
    let _records = records();
    let launch = identity_of(dir, run_id, IdentityRecord::Launch);
    let binding = identity_of(dir, run_id, IdentityRecord::Binding);
    let mut table = holds();
    let table = table.get_or_insert_with(HashMap::new);
    if let Some(hold) = table.get_mut(run_id)
        && !(hold.launch.same(&launch) && hold.binding.same(&binding))
    {
        hold.spend();
    }
    let refusal = match judged {
        Ok(_) => return Verdict::Pass,
        Err(refusal) => refusal,
    };
    if refusal.cause() != StopCause::StillRunning
        && let Some(hold) = table.get_mut(run_id)
        && hold.valid(&launch, &binding)
    {
        hold.spend();
        return Verdict::Pass;
    }
    table.insert(
        run_id.to_owned(),
        Hold {
            refusal: NEXT.fetch_add(1, Ordering::Relaxed),
            launch,
            binding,
            verified,
            facts: kept(facts),
            granted: None,
            spent: false,
        },
    );
    Verdict::Refuse(Refused {
        refusal,
        unreadable: launch.unconfirmable() || binding.unconfirmable(),
    })
}

/// The confirmation of an explicit Continue (ContinueChat): grants the refusal number the user observed, if
/// it is still the hold's, unspent and not granted yet, and both records are still what it was
/// made on. Returns the number granted. A number that is not the hold's current one grants
/// nothing and touches nothing; a record that changed or cannot be read voids the number.
#[must_use]
pub fn grant_continue(run_id: &str, observed: Option<u64>) -> Option<u64> {
    grant_in(&hub::host_services()?.run_dir(run_id), run_id, observed)
}

fn grant_in(dir: &RunDir, run_id: &str, observed: Option<u64>) -> Option<u64> {
    let observed = observed?;
    let open = |hold: &Hold| hold.refusal == observed && !hold.spent && hold.granted.is_none();
    if !holds().as_ref()?.get(run_id).is_some_and(open) {
        return None;
    }
    let _records = records();
    let launch = identity_of(dir, run_id, IdentityRecord::Launch);
    let binding = identity_of(dir, run_id, IdentityRecord::Binding);
    let mut table = holds();
    let hold = table.as_mut()?.get_mut(run_id)?;
    // Another refusal took the hold's place meanwhile: it is not this grant's to void.
    if !open(hold) {
        return None;
    }
    if !(hold.launch.same(&launch) && hold.binding.same(&binding)) {
        hold.spend();
        return None;
    }
    hold.granted = Some(hold.refusal);
    Some(hold.refusal)
}

/// A launch entry (`mark`, `mark_check`) voids the run's current number whatever comes of its
/// marker. The hold stays. Called with `RECORDS` held, before any I/O.
pub(super) fn invalidate(run_id: &str) {
    if let Some(hold) = holds().as_mut().and_then(|holds| holds.get_mut(run_id)) {
        hold.spend();
    }
}

/// A session of the run was started: the refusal is over.
pub(in crate::provider::claude_agent_sdk) fn launched(run_id: &str) {
    forget(run_id);
}

/// The run was deleted (or a new core starts): nothing is held for it.
pub(in crate::provider::claude_agent_sdk) fn forget(run_id: &str) {
    if let Some(holds) = holds().as_mut() {
        holds.remove(run_id);
    }
}

/// A new core holds nothing of the one before it.
pub(in crate::provider::claude_agent_sdk) fn clear_all() {
    *holds() = None;
}

/// The facts a run re-enters with after a refusal: only for a hold that keeps facts, and only
/// while the binding on disk is byte for byte the one they were verified against. A binding that
/// is another, unreadable or gone voids the number (the facts and the digest stay).
#[must_use]
pub fn held_restart(run_id: &str) -> Option<Vec<BoundaryFact>> {
    held_restart_in(&hub::host_services()?.run_dir(run_id), run_id)
}

fn held_restart_in(dir: &RunDir, run_id: &str) -> Option<Vec<BoundaryFact>> {
    let (facts, verified, n) = {
        let table = holds();
        let hold = table.as_ref()?.get(run_id)?;
        if hold.facts.is_empty() {
            return None;
        }
        (hold.facts.clone(), hold.verified?, hold.refusal)
    };
    let seen = dir.seen();
    if matches!(seen, Seen::Bytes(digest) if digest == verified) {
        return Some(facts);
    }
    tracing::warn!(
        run = run_id,
        "the session record is not the one the refused restart summary was verified against: its facts are not carried"
    );
    check_verified(run_id, n, &seen);
    None
}

#[cfg(feature = "live-test-endpoints")]
mod hooks {
    use std::{
        collections::HashSet,
        sync::{Mutex, PoisonError},
    };

    use super::IdentityRecord;

    static FAILS: Mutex<Option<HashSet<(String, IdentityRecord)>>> = Mutex::new(None);

    pub(super) fn take(run_id: &str, record: IdentityRecord) -> bool {
        FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
            .is_some_and(|fails| fails.remove(&(run_id.to_owned(), record)))
    }

    pub(super) fn fail(run_id: &str, record: IdentityRecord) {
        FAILS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert_with(HashSet::new)
            .insert((run_id.to_owned(), record));
    }
}

#[cfg(not(feature = "live-test-endpoints"))]
mod hooks {
    use super::IdentityRecord;

    pub(super) const fn take(_: &str, _: IdentityRecord) -> bool {
        false
    }
}

/// Makes the next read of `record` of `run_id` by the hold (at a refusal, a grant or a
/// consumption; never the verification of the binding and never `held_restart`) fail once, so
/// that the identity is unconfirmable. Tests only.
#[cfg(feature = "live-test-endpoints")]
pub fn fail_next_identity_read_for_tests(run_id: &str, record: IdentityRecord) {
    hooks::fail(run_id, record);
}

/// What a test may see of a hold. Tests only.
#[cfg(feature = "live-test-endpoints")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopHoldView {
    pub refusal: u64,
    pub granted: Option<u64>,
    pub spent: bool,
    pub launch_unconfirmable: bool,
    pub binding_unconfirmable: bool,
    /// How many facts the hold keeps.
    pub facts: usize,
    /// Whether the hold has a verified binding digest.
    pub verified: bool,
    /// Whether that digest is the one of the binding on disk now.
    pub verified_is_current: bool,
}

/// The hold on `run_id`. Tests only.
#[cfg(feature = "live-test-endpoints")]
#[must_use]
pub fn stop_hold_for_tests(run_id: &str) -> Option<StopHoldView> {
    let (view, verified) = {
        let table = holds();
        let hold = table.as_ref()?.get(run_id)?;
        (
            StopHoldView {
                refusal: hold.refusal,
                granted: hold.granted,
                spent: hold.spent,
                launch_unconfirmable: hold.launch.unconfirmable(),
                binding_unconfirmable: hold.binding.unconfirmable(),
                facts: hold.facts.len(),
                verified: hold.verified.is_some(),
                verified_is_current: false,
            },
            hold.verified,
        )
    };
    let current = hub::host_services()
        .map(|host| host.run_dir(run_id).seen())
        .and_then(|seen| match seen {
            Seen::Bytes(digest) => Some(digest),
            _ => None,
        });
    Some(StopHoldView {
        verified_is_current: verified.is_some() && verified == current,
        ..view
    })
}

/// Puts a hold on `run_id` as a refusal of a restart summary would, from the records as they are
/// now (no facts), and returns its number: for a test that needs the number to move without a
/// real stage. Tests only; no product path calls it and nothing in the judgement or a grant
/// looks for it.
#[cfg(feature = "live-test-endpoints")]
pub fn refuse_stop_for_tests(run_id: &str) -> u64 {
    let dir = hub::host_services().expect("host services").run_dir(run_id);
    let _records = records();
    let launch = identity_of(&dir, run_id, IdentityRecord::Launch);
    let binding = identity_of(&dir, run_id, IdentityRecord::Binding);
    let verified = match dir.seen() {
        Seen::Bytes(digest) => Some(digest),
        _ => None,
    };
    let refusal = NEXT.fetch_add(1, Ordering::Relaxed);
    holds().get_or_insert_with(HashMap::new).insert(
        run_id.to_owned(),
        Hold {
            refusal,
            launch,
            binding,
            verified,
            facts: Vec::new(),
            granted: None,
            spent: false,
        },
    );
    refusal
}

#[cfg(test)]
mod tests;
