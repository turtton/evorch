//! Asking about interrupted calls after a restart of the core (ADR 0056 §10).
//!
//! Nothing here decides what happened to a call. Every interrupted call may have executed,
//! and what a ledger says is shown as an untrusted observation for matching identifiers,
//! not as the outcome of that call. The only request sent is `list`; nothing is sent again,
//! adopted or stored.
//!
//! 1. [`plan`] says what to ask of which live environment.
//! 2. [`list_calls`] asks it.
//! 3. [`interpret`] puts the answers beside what the core's dispatch journal holds.
//! 4. [`notices`] words one bounded notice per interrupted call.
//!
//! [`read_gate`] is separate: it asks an environment whether it takes new calls.
//!
//! Only the order of the items has a meaning. Environments, attempts, ledger entries and
//! journal rows are sets, so the same facts in another order give the same report.
//!
//! What calls this must keep these rules:
//!
//! * One recovery of a run at a time. A report that [needs
//!   attention](RecoveryReport::needs_attention) is shown to the lead and the user.
//! * A notice is not proof that the host wrote it. Putting it into a conversation needs a
//!   path only the host can use, with its own receipt.
//! * Nothing is adopted here ([`crate::session::SessionPool::adopt`]): only an owner that
//!   can tell that no other watcher holds a record may do that.

use std::collections::{BTreeMap, BTreeSet};

use cloud::EnvironmentId;

use crate::protocol::{
    GateStatus, GateSummary, ListEntry, Listed, MAX_ID_TEXT, MAX_LIST_CALL_IDS, StateKind,
    StateSummary, is_call_id,
};

use super::outcome::NotSent;
use super::pool::{Control, ControlError};
use super::seam::{DispatchEntry, Incarnation, SessionKey};

mod notice;
#[cfg(test)]
mod tests;

pub use notice::{NOTICE_HEADER, NOTICE_MAX_BYTES, RecoveryNotice, notice_id, notices};

const MAX_INTERRUPTION_ID: usize = 256;

/// One interruption of one tool call. The host issues it once and keeps it; unlike a call
/// id it is not used again, so it names the notice.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct InterruptionId(String);

impl InterruptionId {
    /// `None` unless `id` has 1 to 256 bytes.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Option<Self> {
        let id = id.into();
        (!id.is_empty() && id.len() <= MAX_INTERRUPTION_ID).then_some(Self(id))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Where the host's routing puts the tool of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteHint {
    /// In the environment.
    Remote,
    /// In the core; calls it makes may run in the environment.
    Parent,
    Unknown,
}

/// A tool call the restart interrupted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryItem {
    pub interruption: InterruptionId,
    pub call_id: String,
    pub tool: String,
    pub hint: RouteHint,
}

/// What the owner of environments knows about one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnvState {
    Live,
    Closing,
    DestroyRecorded,
    DestroyConfirmed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadEnvironment {
    pub key: SessionKey,
    pub state: EnvState,
}

/// A readable entry of the dispatch journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRow {
    pub entry: DispatchEntry,
    /// The interruption the call belongs to; a call made by a tool has its parent's.
    pub interruption: Option<InterruptionId>,
}

/// The journal of one run, as far as it can be read. The default is a journal that is not
/// there.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JournalView {
    pub rows: Vec<JournalRow>,
    pub unreadable_rows: u32,
    pub available: bool,
}

/// Why a list request has no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ListFailure {
    Control(ControlError),
    /// A call id is over the bound of the protocol and was not sent.
    InvalidId,
    /// No [`Control`] could be had.
    NoSession(NotSent),
}

/// What keeps an answer from being the whole ledger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Damage {
    pub no_ledger: bool,
    pub ledger_id_unreadable: bool,
    pub unreadable: u64,
    pub orphans: u64,
    pub oversize: u64,
    pub scan_errors: u64,
    pub truncated: bool,
    /// Entries that were not asked for.
    pub unexpected: u64,
    /// Entries of a record id the answer held more than once.
    pub duplicate_entries: u64,
    /// The answer calls itself incomplete and nothing above says why.
    pub unexplained: bool,
}

impl Damage {
    fn merge(&mut self, other: &Self) {
        self.no_ledger |= other.no_ledger;
        self.ledger_id_unreadable |= other.ledger_id_unreadable;
        self.unreadable = self.unreadable.max(other.unreadable);
        self.orphans = self.orphans.max(other.orphans);
        self.oversize = self.oversize.max(other.oversize);
        self.scan_errors = self.scan_errors.max(other.scan_errors);
        self.truncated |= other.truncated;
        self.unexpected = self.unexpected.max(other.unexpected);
        self.duplicate_entries = self.duplicate_entries.max(other.duplicate_entries);
        self.unexplained |= other.unexplained;
    }
}

/// An answer to a list request with what cannot be trusted taken out of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerScan {
    pub entries: Vec<ListEntry>,
    /// The executor's own claim.
    pub claimed_complete: bool,
    pub damage: Damage,
}

impl LedgerScan {
    /// Drops entries that match none of `asked`, and every entry of a record id that the
    /// answer holds twice: one answer is one moment, so neither copy can be preferred.
    #[must_use]
    pub fn new(listed: Listed, asked: &[String]) -> Self {
        let asked: BTreeSet<&str> = asked.iter().map(String::as_str).collect();
        let (mut seen, mut repeated) = (BTreeSet::new(), BTreeSet::new());
        for entry in &listed.entries {
            if !seen.insert(entry.id.as_str()) {
                repeated.insert(entry.id.clone());
            }
        }
        let mut damage = Damage {
            no_ledger: !listed.ledger.present,
            ledger_id_unreadable: !listed.ledger.id_ok,
            unreadable: listed.unreadable,
            orphans: listed.orphans,
            oversize: listed.oversize,
            scan_errors: listed.scan_errors,
            truncated: listed.truncated,
            unexpected: 0,
            duplicate_entries: 0,
            unexplained: false,
        };
        let mut entries = Vec::new();
        for entry in listed.entries {
            let expected = asked.contains(entry.call_id.as_str())
                || entry
                    .parent_call_id
                    .as_deref()
                    .is_some_and(|parent| asked.contains(parent));
            let duplicate = repeated.contains(&entry.id);
            damage.unexpected += u64::from(!expected);
            damage.duplicate_entries += u64::from(duplicate);
            if expected && !duplicate {
                entries.push(entry);
            }
        }
        damage.unexplained = !listed.complete && damage == Damage::default();
        Self {
            entries,
            claimed_complete: listed.complete,
            damage,
        }
    }

    #[must_use]
    pub fn complete(&self) -> bool {
        self.claimed_complete && self.damage == Damage::default()
    }

    /// The damage, never empty for a scan that is not complete.
    fn gaps(&self) -> Damage {
        let mut damage = self.damage;
        damage.unexplained |= !self.claimed_complete && damage == Damage::default();
        damage
    }
}

/// One list request and what came of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListAttempt {
    pub run_id: String,
    pub key: SessionKey,
    pub call_ids: Vec<String>,
    pub answer: Result<LedgerScan, ListFailure>,
}

/// Everything known about the interrupted calls of one run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryInput {
    pub run_id: String,
    /// In the order of interruption.
    pub items: Vec<RecoveryItem>,
    pub journal: JournalView,
    /// The environments of the run's thread.
    pub environments: Vec<ThreadEnvironment>,
    pub attempts: Vec<ListAttempt>,
}

/// What to ask one environment about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListPlan {
    pub key: SessionKey,
    pub call_ids: Vec<String>,
}

/// What the dispatch journal says about one interruption.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DispatchFinding {
    /// One row, and no doubt that it is this call's: only this environment is a candidate.
    Recorded(SessionKey),
    NoEntry,
    Unreadable,
    /// Rows that may belong to the call do not identify its dispatch.
    Ambiguous {
        rows: u32,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum FailureKind {
    InvalidRequest,
    Retired,
    Transport,
    InvalidId,
    NoSession,
    Other,
}

impl FailureKind {
    fn of(failure: &ListFailure) -> Self {
        match failure {
            ListFailure::Control(ControlError::InvalidRequest) => Self::InvalidRequest,
            ListFailure::Control(ControlError::Retired) => Self::Retired,
            ListFailure::Control(ControlError::Transport(_)) => Self::Transport,
            ListFailure::InvalidId => Self::InvalidId,
            ListFailure::NoSession(_) => Self::NoSession,
        }
    }
}

/// How much of one candidate environment's ledger was read for one call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Coverage {
    Complete,
    Incomplete(Damage),
    Failed(BTreeSet<FailureKind>),
    /// Live, and not asked.
    NotAsked,
    Closing,
    Destroyed,
    StateUnknown,
}

/// The state of an observed record. In the order the notice names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObservedKind {
    FinishedError,
    FinishedOk,
    Finished,
    FinishedUnreadable,
    Interrupted,
    NotExecuted,
    Running,
    Stopping,
    ResultUnsettled,
    StopUnconfirmed,
    Unknown,
    NoRecord,
}

impl ObservedKind {
    fn of(state: StateSummary) -> Self {
        match (state.state, state.is_error) {
            (StateKind::Finished, Some(true)) => Self::FinishedError,
            (StateKind::Finished, Some(false)) => Self::FinishedOk,
            (StateKind::Finished, None) => Self::Finished,
            (StateKind::FinishedUnreadable, _) => Self::FinishedUnreadable,
            (StateKind::Interrupted, _) => Self::Interrupted,
            (StateKind::NotExecuted, _) => Self::NotExecuted,
            (StateKind::Running, _) => Self::Running,
            (StateKind::Stopping, _) => Self::Stopping,
            (StateKind::ResultUnsettled, _) => Self::ResultUnsettled,
            (StateKind::StopUnconfirmed, _) => Self::StopUnconfirmed,
            (StateKind::Unknown, _) => Self::Unknown,
            (StateKind::NoRecord, _) => Self::NoRecord,
        }
    }

    /// The protocol's own name.
    fn label(self) -> &'static str {
        match self {
            Self::FinishedError => "finished(is_error=true)",
            Self::FinishedOk => "finished(is_error=false)",
            Self::Finished => "finished",
            Self::FinishedUnreadable => "finished_unreadable",
            Self::Interrupted => "interrupted",
            Self::NotExecuted => "not_executed",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::ResultUnsettled => "result_unsettled",
            Self::StopUnconfirmed => "stop_unconfirmed",
            Self::Unknown => "unknown",
            Self::NoRecord => "no_record",
        }
    }
}

/// Ledger records that carry an identifier of a call. Untrusted, and not shown to belong
/// to that call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Observed {
    /// Records, one per environment and record id.
    pub records: u32,
    /// Observations per state; a record seen in two states counts in both.
    pub kinds: BTreeMap<ObservedKind, u32>,
    /// Records of the call id that name another tool or a parent call.
    pub identity_mismatch: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemReport {
    pub interruption: InterruptionId,
    pub call_id: String,
    pub tool: String,
    pub hint: RouteHint,
    pub dispatch: DispatchFinding,
    /// Of every candidate environment.
    pub coverage: Vec<(SessionKey, Coverage)>,
    /// Records with the call id.
    pub direct: Observed,
    /// Records that name the call id as their parent.
    pub children: Observed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentReport {
    pub key: SessionKey,
    pub state: EnvState,
    pub damage: Damage,
    pub failures: BTreeSet<FailureKind>,
}

/// Input that names another run, an unknown environment or an interruption twice.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ignored {
    /// Attempts of another run or of a key nothing else names.
    pub attempts: u32,
    /// Journal rows of another run. They never identify a dispatch.
    pub journal_rows: u32,
    pub duplicate_items: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryReport {
    pub run_id: String,
    pub items: Vec<ItemReport>,
    pub environments: Vec<EnvironmentReport>,
    pub ignored: Ignored,
}

impl RecoveryReport {
    /// Whether something could not be read or did not fit, and a person should hear of it.
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        self.ignored != Ignored::default()
            || self.environments.iter().any(|environment| {
                environment.damage != Damage::default() || !environment.failures.is_empty()
            })
            || self.items.iter().any(|item| {
                matches!(
                    item.dispatch,
                    DispatchFinding::Unreadable | DispatchFinding::Ambiguous { .. }
                )
            })
    }
}

/// What the gate of an environment says now.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GateReading {
    Free,
    Held {
        holder: String,
        state: Option<StateSummary>,
    },
    Unreadable,
    Missing,
    /// The answer contradicts itself or names a holder that is no record id.
    InvalidHolder,
}

impl GateReading {
    #[must_use]
    pub fn from_summary(gate: &GateSummary) -> Self {
        match gate.status {
            GateStatus::Unreadable => Self::Unreadable,
            GateStatus::Missing => Self::Missing,
            GateStatus::Ok => match (&gate.holder, gate.holder_state) {
                (None, None) => Self::Free,
                (Some(holder), state) if is_call_id(holder) => Self::Held {
                    holder: holder.clone(),
                    state,
                },
                _ => Self::InvalidHolder,
            },
        }
    }

    /// Only a free gate, or one whose holder is final, takes a new call.
    #[must_use]
    pub fn blocks_new_calls(&self) -> bool {
        match self {
            Self::Free => false,
            Self::Held { state, .. } => !state.is_some_and(|state| state.state.is_final()),
            Self::Unreadable | Self::Missing | Self::InvalidHolder => true,
        }
    }
}

/// Keys in the order they are reported in.
type Order = (Incarnation, EnvironmentId);

fn order(key: &SessionKey) -> Order {
    (key.incarnation, key.env.clone())
}

fn key((incarnation, env): Order) -> SessionKey {
    SessionKey { env, incarnation }
}

fn count(length: usize) -> u32 {
    u32::try_from(length).unwrap_or(u32::MAX)
}

/// One state per key: states that disagree make it unknown.
fn states(environments: &[ThreadEnvironment]) -> BTreeMap<Order, EnvState> {
    let mut states = BTreeMap::new();
    for environment in environments {
        let state = states
            .entry(order(&environment.key))
            .or_insert(environment.state);
        if *state != environment.state {
            *state = EnvState::Unknown;
        }
    }
    states
}

/// An item and the environments it may have run in.
struct Traced<'a> {
    item: &'a RecoveryItem,
    dispatch: DispatchFinding,
    candidates: BTreeSet<Order>,
}

/// The first item of each interruption, in order.
fn traced<'a>(input: &'a RecoveryInput, states: &BTreeMap<Order, EnvState>) -> Vec<Traced<'a>> {
    // Whether a later item of the same interruption says something else.
    let mut contested: BTreeMap<&InterruptionId, (&RecoveryItem, bool)> = BTreeMap::new();
    let mut firsts = Vec::new();
    for item in &input.items {
        match contested.get_mut(&item.interruption) {
            Some((first, differs)) => *differs |= *first != item,
            None => {
                contested.insert(&item.interruption, (item, false));
                firsts.push(item);
            }
        }
    }
    firsts
        .into_iter()
        .map(|item| {
            let differs = contested
                .get(&item.interruption)
                .is_some_and(|(_, differs)| *differs);
            trace(input, item, differs, states)
        })
        .collect()
}

/// Narrows the candidates to one environment only when nothing leaves a doubt.
fn trace<'a>(
    input: &RecoveryInput,
    item: &'a RecoveryItem,
    contested: bool,
    states: &BTreeMap<Order, EnvState>,
) -> Traced<'a> {
    let of_item = |row: &JournalRow| row.interruption.as_ref() == Some(&item.interruption);
    let related: Vec<&JournalRow> = input
        .journal
        .rows
        .iter()
        .filter(|row| of_item(row) || row.entry.call_id == item.call_id)
        .collect();
    let readable = input.journal.available && input.journal.unreadable_rows == 0;
    let recorded = match related.as_slice() {
        [row]
            if readable
                && !contested
                && item.hint != RouteHint::Parent
                && of_item(row)
                && row.entry.run_id == input.run_id
                && row.entry.call_id == item.call_id
                && row.entry.parent_call_id.is_none()
                && row.entry.tool == item.tool =>
        {
            Some(&row.entry.key)
        }
        _ => None,
    };
    if let Some(recorded) = recorded {
        return Traced {
            item,
            dispatch: DispatchFinding::Recorded(recorded.clone()),
            candidates: BTreeSet::from([order(recorded)]),
        };
    }
    let dispatch = if !readable {
        DispatchFinding::Unreadable
    } else if related.is_empty() {
        DispatchFinding::NoEntry
    } else {
        DispatchFinding::Ambiguous {
            rows: count(related.len()),
        }
    };
    // Neither a confirmed destruction nor an unasked environment shows that nothing ran.
    let mut candidates: BTreeSet<Order> = states
        .iter()
        .filter(|(_, state)| **state != EnvState::DestroyConfirmed)
        .map(|(order, _)| order.clone())
        .collect();
    candidates.extend(related.iter().map(|row| order(&row.entry.key)));
    if item.hint == RouteHint::Parent {
        let children = input
            .journal
            .rows
            .iter()
            .filter(|row| row.entry.parent_call_id.as_deref() == Some(item.call_id.as_str()));
        candidates.extend(children.map(|row| order(&row.entry.key)));
    }
    Traced {
        item,
        dispatch,
        candidates,
    }
}

/// What to ask of the live environments, in the order of their keys.
#[must_use]
pub fn plan(input: &RecoveryInput) -> Vec<ListPlan> {
    let states = states(&input.environments);
    let mut wanted: BTreeMap<Order, BTreeSet<&str>> = BTreeMap::new();
    for traced in traced(input, &states) {
        if traced.item.call_id.is_empty() {
            continue;
        }
        for candidate in traced.candidates {
            if states.get(&candidate) == Some(&EnvState::Live) {
                wanted
                    .entry(candidate)
                    .or_default()
                    .insert(&traced.item.call_id);
            }
        }
    }
    wanted
        .into_iter()
        .map(|(order, call_ids)| ListPlan {
            key: key(order),
            call_ids: call_ids.into_iter().map(str::to_owned).collect(),
        })
        .collect()
}

/// One record in one state, however often it was seen so.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Sighting<'a> {
    environment: Order,
    record_id: &'a str,
    call_id: &'a str,
    parent_call_id: Option<&'a str>,
    tool: &'a str,
    kind: ObservedKind,
}

/// Counts `sightings`; `mismatched` picks those that name something else than the call.
fn observed<'a>(
    sightings: impl Iterator<Item = &'a Sighting<'a>>,
    mismatched: impl Fn(&Sighting<'_>) -> bool,
) -> Observed {
    let (mut records, mut other) = (BTreeSet::new(), BTreeSet::new());
    let mut kinds: BTreeMap<ObservedKind, u32> = BTreeMap::new();
    for sighting in sightings {
        let record = (&sighting.environment, sighting.record_id);
        records.insert(record);
        if mismatched(sighting) {
            other.insert(record);
        }
        let seen = kinds.entry(sighting.kind).or_default();
        *seen = seen.saturating_add(1);
    }
    Observed {
        records: count(records.len()),
        kinds,
        identity_mismatch: count(other.len()),
    }
}

fn coverage(
    attempts: &[&ListAttempt],
    candidate: &Order,
    call_id: &str,
    state: Option<EnvState>,
) -> Coverage {
    let asked: Vec<&&ListAttempt> = attempts
        .iter()
        .filter(|attempt| {
            order(&attempt.key) == *candidate && attempt.call_ids.iter().any(|id| id == call_id)
        })
        .collect();
    if asked.is_empty() {
        return match state {
            Some(EnvState::Live) => Coverage::NotAsked,
            Some(EnvState::Closing | EnvState::DestroyRecorded) => Coverage::Closing,
            Some(EnvState::DestroyConfirmed) => Coverage::Destroyed,
            Some(EnvState::Unknown) | None => Coverage::StateUnknown,
        };
    }
    let failures: BTreeSet<FailureKind> = asked
        .iter()
        .filter_map(|attempt| attempt.answer.as_ref().err().map(FailureKind::of))
        .collect();
    if !failures.is_empty() {
        return Coverage::Failed(failures);
    }
    let scans = || {
        asked
            .iter()
            .filter_map(|attempt| attempt.answer.as_ref().ok())
    };
    if scans().all(LedgerScan::complete) {
        return Coverage::Complete;
    }
    let mut damage = Damage::default();
    scans().for_each(|scan| damage.merge(&scan.gaps()));
    Coverage::Incomplete(damage)
}

/// Puts the answers beside the journal. It never fails and decides no outcome.
#[must_use]
pub fn interpret(input: &RecoveryInput) -> RecoveryReport {
    let states = states(&input.environments);
    let mut known: BTreeSet<Order> = states.keys().cloned().collect();
    known.extend(input.journal.rows.iter().map(|row| order(&row.entry.key)));
    let attempts: Vec<&ListAttempt> = input
        .attempts
        .iter()
        .filter(|attempt| attempt.run_id == input.run_id && known.contains(&order(&attempt.key)))
        .collect();
    let sightings: BTreeSet<Sighting<'_>> = attempts
        .iter()
        .filter_map(|attempt| Some((order(&attempt.key), attempt.answer.as_ref().ok()?)))
        .flat_map(|(environment, scan)| {
            scan.entries.iter().map(move |entry| Sighting {
                environment: environment.clone(),
                record_id: &entry.id,
                call_id: &entry.call_id,
                parent_call_id: entry.parent_call_id.as_deref(),
                tool: &entry.tool,
                kind: ObservedKind::of(entry.state),
            })
        })
        .collect();

    let traced = traced(input, &states);
    let ignored = Ignored {
        attempts: count(input.attempts.len() - attempts.len()),
        journal_rows: count(
            input
                .journal
                .rows
                .iter()
                .filter(|row| row.entry.run_id != input.run_id)
                .count(),
        ),
        duplicate_items: count(input.items.len() - traced.len()),
    };

    let mut reported: BTreeSet<Order> = states.keys().cloned().collect();
    reported.extend(attempts.iter().map(|attempt| order(&attempt.key)));
    let items = traced
        .into_iter()
        .map(|traced| {
            let item = traced.item;
            let call_id = item.call_id.as_str();
            reported.extend(traced.candidates.iter().cloned());
            let coverage = traced
                .candidates
                .into_iter()
                .map(|candidate| {
                    let state = states.get(&candidate).copied();
                    let coverage = coverage(&attempts, &candidate, call_id, state);
                    (key(candidate), coverage)
                })
                .collect();
            let direct = observed(
                sightings
                    .iter()
                    .filter(|sighting| sighting.call_id == call_id),
                |sighting| sighting.tool != item.tool || sighting.parent_call_id.is_some(),
            );
            let children = observed(
                sightings.iter().filter(|sighting| {
                    sighting.parent_call_id == Some(call_id) && sighting.call_id != call_id
                }),
                |_| false,
            );
            ItemReport {
                interruption: item.interruption.clone(),
                call_id: item.call_id.clone(),
                tool: item.tool.clone(),
                hint: item.hint,
                dispatch: traced.dispatch,
                coverage,
                direct,
                children,
            }
        })
        .collect();

    let environments = reported
        .into_iter()
        .map(|environment| {
            let (mut damage, mut failures) = (Damage::default(), BTreeSet::new());
            for attempt in &attempts {
                if order(&attempt.key) != environment {
                    continue;
                }
                match &attempt.answer {
                    Ok(scan) => damage.merge(&scan.gaps()),
                    Err(failure) => {
                        failures.insert(FailureKind::of(failure));
                    }
                }
            }
            let state = states.get(&environment).copied();
            EnvironmentReport {
                key: key(environment),
                state: state.unwrap_or(EnvState::Unknown),
                damage,
                failures,
            }
        })
        .collect();

    RecoveryReport {
        run_id: input.run_id.clone(),
        items,
        environments,
        ignored,
    }
}

/// Lists the records of `call_ids` and of the calls they made, a request at a time. Ids
/// over the protocol's bound are not sent. Once the control or its session is lost nothing
/// more is sent. Nothing is retried.
pub async fn list_calls(control: &Control, run_id: &str, call_ids: &[String]) -> Vec<ListAttempt> {
    let unique: BTreeSet<&String> = call_ids.iter().collect();
    let (over, fit): (Vec<String>, Vec<String>) = unique
        .into_iter()
        .cloned()
        .partition(|id| id.len() > MAX_ID_TEXT);
    let attempt = |call_ids, answer| ListAttempt {
        run_id: run_id.to_owned(),
        key: control.key().clone(),
        call_ids,
        answer,
    };
    let mut attempts = Vec::new();
    if !over.is_empty() {
        attempts.push(attempt(over, Err(ListFailure::InvalidId)));
    }
    let mut lost: Option<ControlError> = None;
    for chunk in fit.chunks(MAX_LIST_CALL_IDS) {
        let listed = match &lost {
            Some(error) => Err(error.clone()),
            None => control.list(run_id, chunk).await,
        };
        if let Err(error @ (ControlError::Retired | ControlError::Transport(_))) = &listed {
            lost = Some(error.clone());
        }
        let answer = listed
            .map(|listed| LedgerScan::new(listed, chunk))
            .map_err(ListFailure::Control);
        attempts.push(attempt(chunk.to_vec(), answer));
    }
    attempts
}

/// Asks what the gate says now, with a list request that names no call. The executor
/// scans its whole ledger for it, so the time grows with the records.
///
/// # Errors
/// No answer. A failure is never a free gate.
pub async fn read_gate(control: &Control) -> Result<GateReading, ListFailure> {
    let listed = control.list("", &[]).await.map_err(ListFailure::Control)?;
    Ok(GateReading::from_summary(&listed.gate))
}
