//! The environment cap of cloud lanes (ADR 0056 §5, §8): which starts may proceed under the
//! user-wide and the per-project ceilings.
//!
//! [`CapBook`] is synchronous, has one owner, and does no I/O and reads no clock. It holds only
//! what counts against the cap. Persisting it, calling a provider and deciding what proves that
//! a start did or did not happen belong to the caller.
//!
//! Usage is the number of distinct keys among the start obligations (and unreadable ledger
//! rows) that are not waived, the environments that are or may be running, and the
//! reservations. An environment (provider and name) is one key wherever it appears; whatever
//! has no verified name is a key of its own. A key counts for a project when any of its
//! entries is certainly that project's.
//!
//! # Caller contract
//! - When an [`Event::StartOutcome`] reports [`Evidence::DefinitiveEffect`] and the environment
//!   runs or may run, its [`Event::Running`] is already applied or is in the same batch.
//!   Otherwise the slot is free in between and a waiting request can take it.
//! - A [`RowToken`] names the obligation of one row and is never used again.
//! - [`CapBook::cancel`] decides nothing; call [`CapBook::reevaluate`] after it.
//! - A counted key permits nothing else; in particular it proves no ownership.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use cloud::EnvironmentName;
use config::{CloudAtCap, CloudProviderKind};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ThreadKey(pub String);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ProjectKey(pub String);

/// An environment by its provider and verified name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvKey {
    pub provider: CloudProviderKind,
    pub name: EnvironmentName,
}

impl Ord for EnvKey {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.provider as u8, self.name.as_str()).cmp(&(other.provider as u8, other.name.as_str()))
    }
}

impl PartialOrd for EnvKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct OpId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum StartKind {
    Create,
    Fork,
    Wake,
}

/// One start operation of one lane incarnation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct OpRef {
    pub thread: ThreadKey,
    pub incarnation: u32,
    pub op: OpId,
    pub kind: StartKind,
}

/// The identity of one unreadable ledger row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RowToken(pub String);

/// The identity of one observation that has no verified name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EvidenceToken(pub String);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ObligationId {
    Start(OpRef),
    Unreadable(RowToken),
}

/// What a running environment is known by.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RunKey {
    Env(EnvKey),
    Opaque(EvidenceToken),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attribution {
    Project(ProjectKey),
    /// Counts against the user-wide ceiling only.
    Uncertain,
}

impl Attribution {
    fn project(&self) -> Option<&ProjectKey> {
        match self {
            Self::Project(project) => Some(project),
            Self::Uncertain => None,
        }
    }
}

/// What the caller learned about a start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    DefinitiveEffect,
    ProvenNoOp,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanActor {
    pub surface: String,
    pub client: String,
}

/// A person's decision to stop counting one obligation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiver {
    pub by: HumanActor,
    pub at_ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A new start, before it is sent. Needs the lane reservation of the same thread,
    /// environment and project.
    StartRecorded {
        op: OpRef,
        env: EnvKey,
        attribution: Attribution,
        reservation: ReservationId,
    },
    /// A start found again after a restart; its outcome is unknown.
    StartRestored {
        op: OpRef,
        env: Option<EnvKey>,
        attribution: Attribution,
    },
    /// The only way, besides a waiver, to stop counting a start.
    StartOutcome {
        op: OpRef,
        evidence: Evidence,
    },
    /// A ledger row that cannot be read: an obligation of unknown outcome. It is no evidence
    /// that anything runs.
    UnreadableRow {
        token: RowToken,
        env: Option<EnvKey>,
        attribution: Attribution,
    },
    /// A persisted waiver, under the rules of [`CapBook::waive`].
    WaiverRestored {
        id: ObligationId,
        waiver: Waiver,
    },
    /// An environment runs or may run. Observing a key again replaces its attribution with a
    /// project, but an uncertain observation keeps the project already known: forgetting it
    /// would undercount that project's ceiling. [`Event::NotRunning`] removes the key with its
    /// attribution.
    Running {
        key: RunKey,
        attribution: Attribution,
    },
    NotRunning {
        key: RunKey,
    },
    /// Withdraws the waiting requests of the thread and nothing else.
    ThreadClosed {
        thread: ThreadKey,
    },
}

/// A ceiling and what happens to a lane request that reaches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub max: u32,
    pub at_cap: CloudAtCap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitsUnavailable;

/// The settings in effect now; read at every decision.
pub trait CapLimits {
    fn user(&self) -> Limit;

    /// # Errors
    /// The project's cloud settings are not usable.
    fn project(&self, project: &ProjectKey) -> Result<Limit, LimitsUnavailable>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Lane {
        thread: ThreadKey,
        project: ProjectKey,
        env: EnvKey,
    },
    /// A template build. It waits at the cap even where lanes are refused.
    Build { project: ProjectKey },
}

impl Request {
    fn project(&self) -> &ProjectKey {
        match self {
            Self::Lane { project, .. } | Self::Build { project } => project,
        }
    }

    fn lane_thread(&self) -> Option<&ThreadKey> {
        match self {
            Self::Lane { thread, .. } => Some(thread),
            Self::Build { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReservationId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TicketId(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    Granted(ReservationId),
    Queued(TicketId),
    Refused(Refusal),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    AtCap,
    SettingsUnavailable,
    /// The thread already waits or holds a reservation.
    Duplicate,
}

/// What became of a waiting request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Granted {
        ticket: TicketId,
        reservation: ReservationId,
    },
    Refused {
        ticket: TicketId,
        reason: Refusal,
    },
    Cancelled {
        ticket: TicketId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaiveError {
    NotFound,
    /// The start is in flight; only an unknown outcome can be waived.
    NotWaivable,
    AlreadyWaived,
}

impl fmt::Display for WaiveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotFound => "no such obligation",
            Self::NotWaivable => "the start is in flight",
            Self::AlreadyWaived => "the obligation is already waived",
        })
    }
}

impl std::error::Error for WaiveError {}

/// Why a batch of events was not applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventError {
    /// A new start without the matching lane reservation.
    ReservationMismatch,
    /// The id already names an obligation with other content.
    ConflictingObligation,
    /// An outcome for a start that is not open.
    UnknownStart,
    /// A restored waiver that [`CapBook::waive`] would not allow.
    Waiver(WaiveError),
}

impl fmt::Display for EventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservationMismatch => formatter.write_str("no matching lane reservation"),
            Self::ConflictingObligation => {
                formatter.write_str("the obligation is recorded with other content")
            }
            Self::UnknownStart => formatter.write_str("no such open start"),
            Self::Waiver(_) => formatter.write_str("the restored waiver is not allowed"),
        }
    }
}

impl std::error::Error for EventError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Waiver(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartState {
    InFlight,
    Unknown,
    /// Unknown, and not counted.
    Waived(Waiver),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Obligation {
    pub env: Option<EnvKey>,
    pub attribution: Attribution,
    pub state: StartState,
    /// The reservation a new start was recorded under.
    pub reservation: Option<ReservationId>,
}

impl Obligation {
    fn unknown(env: Option<EnvKey>, attribution: Attribution) -> Self {
        Self {
            env,
            attribution,
            state: StartState::Unknown,
            reservation: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaiveReport {
    /// The environment is still counted through something else.
    pub still_counted: bool,
}

/// The distinct keys in use, in total and per project.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub total: usize,
    /// Projects with at least one key.
    pub projects: BTreeMap<ProjectKey, usize>,
}

/// Everything the book holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapSnapshot {
    pub obligations: BTreeMap<ObligationId, Obligation>,
    pub running: BTreeMap<RunKey, Attribution>,
    pub reservations: BTreeMap<ReservationId, Request>,
    /// Waiting requests in queue order.
    pub tickets: Vec<(TicketId, Request)>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum CountKey<'a> {
    Env(&'a EnvKey),
    Opaque(&'a EvidenceToken),
    Obligation(&'a ObligationId),
    Build(ReservationId),
}

/// Each counted key with the projects it certainly belongs to.
type Tally<'a> = BTreeMap<CountKey<'a>, BTreeSet<&'a ProjectKey>>;

fn obligation_key<'a>(id: &'a ObligationId, obligation: &'a Obligation) -> CountKey<'a> {
    obligation
        .env
        .as_ref()
        .map_or(CountKey::Obligation(id), CountKey::Env)
}

fn reservation_key(id: ReservationId, request: &Request) -> CountKey<'_> {
    match request {
        Request::Lane { env, .. } => CountKey::Env(env),
        Request::Build { .. } => CountKey::Build(id),
    }
}

fn count_for<'a>(tally: &Tally<'a>, project: &'a ProjectKey) -> usize {
    tally
        .values()
        .filter(|projects| projects.contains(project))
        .count()
}

fn exceeds(count: usize, limit: Limit) -> bool {
    usize::try_from(limit.max).is_ok_and(|max| count > max)
}

/// Whether one more reservation stays under both ceilings.
enum Fit {
    Yes,
    OverUser,
    OverProject,
}

impl CapSnapshot {
    fn tally(&self) -> Tally<'_> {
        let obligations = self
            .obligations
            .iter()
            .filter(|(_, obligation)| !matches!(obligation.state, StartState::Waived(_)))
            .map(|(id, obligation)| {
                (
                    obligation_key(id, obligation),
                    obligation.attribution.project(),
                )
            });
        let running = self.running.iter().map(|(key, attribution)| {
            let key = match key {
                RunKey::Env(env) => CountKey::Env(env),
                RunKey::Opaque(token) => CountKey::Opaque(token),
            };
            (key, attribution.project())
        });
        let reservations = self
            .reservations
            .iter()
            .map(|(id, request)| (reservation_key(*id, request), Some(request.project())));
        let mut tally = Tally::new();
        for (key, project) in obligations.chain(running).chain(reservations) {
            tally.entry(key).or_default().extend(project);
        }
        tally
    }

    /// Judges the usage as it would be with the reservation added.
    fn fit(&self, id: ReservationId, request: &Request, user: Limit, project: Limit) -> Fit {
        let mut tally = self.tally();
        tally
            .entry(reservation_key(id, request))
            .or_default()
            .insert(request.project());
        if exceeds(tally.len(), user) {
            Fit::OverUser
        } else if exceeds(count_for(&tally, request.project()), project) {
            Fit::OverProject
        } else {
            Fit::Yes
        }
    }

    fn apply(&mut self, event: Event, decisions: &mut Vec<Decision>) -> Result<(), EventError> {
        match event {
            Event::StartRecorded {
                op,
                env,
                attribution,
                reservation,
            } => self.record_start(op, env, attribution, reservation)?,
            Event::StartRestored {
                op,
                env,
                attribution,
            } => {
                let obligation = self
                    .obligations
                    .entry(ObligationId::Start(op))
                    .or_insert_with(|| Obligation::unknown(env.clone(), attribution.clone()));
                if obligation.env != env || obligation.attribution != attribution {
                    return Err(EventError::ConflictingObligation);
                }
                if obligation.state == StartState::InFlight {
                    obligation.state = StartState::Unknown;
                }
            }
            Event::StartOutcome { op, evidence } => {
                let id = ObligationId::Start(op);
                let obligation = self
                    .obligations
                    .get_mut(&id)
                    .ok_or(EventError::UnknownStart)?;
                match evidence {
                    Evidence::DefinitiveEffect | Evidence::ProvenNoOp => {
                        self.obligations.remove(&id);
                    }
                    Evidence::Unknown => {
                        if obligation.state == StartState::InFlight {
                            obligation.state = StartState::Unknown;
                        }
                    }
                }
            }
            Event::UnreadableRow {
                token,
                env,
                attribution,
            } => {
                let obligation = self
                    .obligations
                    .entry(ObligationId::Unreadable(token))
                    .or_insert_with(|| Obligation::unknown(env.clone(), attribution.clone()));
                if obligation.env != env || obligation.attribution != attribution {
                    return Err(EventError::ConflictingObligation);
                }
            }
            Event::WaiverRestored { id, waiver } => {
                let restored = self.obligations.get(&id).is_some_and(|obligation| {
                    matches!(&obligation.state, StartState::Waived(held) if *held == waiver)
                });
                if !restored {
                    self.waive(&id, waiver).map_err(EventError::Waiver)?;
                }
            }
            Event::Running { key, attribution } => match attribution {
                Attribution::Project(_) => {
                    self.running.insert(key, attribution);
                }
                Attribution::Uncertain => {
                    self.running.entry(key).or_insert(attribution);
                }
            },
            Event::NotRunning { key } => {
                self.running.remove(&key);
            }
            Event::ThreadClosed { thread } => {
                self.tickets.retain(|(ticket, request)| {
                    let closed = request.lane_thread() == Some(&thread);
                    if closed {
                        decisions.push(Decision::Cancelled { ticket: *ticket });
                    }
                    !closed
                });
            }
        }
        Ok(())
    }

    fn record_start(
        &mut self,
        op: OpRef,
        env: EnvKey,
        attribution: Attribution,
        reservation: ReservationId,
    ) -> Result<(), EventError> {
        let id = ObligationId::Start(op.clone());
        if let Some(recorded) = self.obligations.get(&id) {
            // The same record again is accepted, even after the reservation is gone.
            let same = recorded.env.as_ref() == Some(&env)
                && recorded.attribution == attribution
                && recorded.reservation == Some(reservation);
            return if same {
                Ok(())
            } else {
                Err(EventError::ConflictingObligation)
            };
        }
        let matches = matches!(
            self.reservations.get(&reservation),
            Some(Request::Lane { thread, project, env: reserved })
                if *thread == op.thread
                    && *reserved == env
                    && attribution.project() == Some(project)
        );
        if !matches {
            return Err(EventError::ReservationMismatch);
        }
        self.obligations.insert(
            id,
            Obligation {
                env: Some(env),
                attribution,
                state: StartState::InFlight,
                reservation: Some(reservation),
            },
        );
        Ok(())
    }

    fn waive(&mut self, id: &ObligationId, waiver: Waiver) -> Result<(), WaiveError> {
        let obligation = self.obligations.get_mut(id).ok_or(WaiveError::NotFound)?;
        match obligation.state {
            StartState::InFlight => Err(WaiveError::NotWaivable),
            StartState::Waived(_) => Err(WaiveError::AlreadyWaived),
            StartState::Unknown => {
                obligation.state = StartState::Waived(waiver);
                Ok(())
            }
        }
    }
}

/// The book of everything that counts against the environment cap, and the queue for it.
///
/// Every method that takes the limits ends with one pass over the queue: requests of projects
/// without usable settings are refused, then the others are granted in order. A request that
/// would exceed its project's ceiling is skipped; one that would exceed the user-wide ceiling
/// ends the pass.
#[derive(Debug, Clone, Default)]
pub struct CapBook {
    state: CapSnapshot,
    /// Numbers reservations and tickets; never reused.
    next_id: u64,
}

impl CapBook {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies the events in order, all or none, then passes over the queue once.
    ///
    /// # Errors
    /// An event is not acceptable; nothing changed.
    pub fn apply(
        &mut self,
        events: Vec<Event>,
        limits: &dyn CapLimits,
    ) -> Result<Vec<Decision>, EventError> {
        let mut next = self.state.clone();
        let mut decisions = Vec::new();
        for event in events {
            next.apply(event, &mut decisions)?;
        }
        self.state = next;
        decisions.extend(self.pass(limits));
        Ok(decisions)
    }

    /// Asks for a slot. The decisions are those about other requests.
    pub fn request(
        &mut self,
        request: Request,
        limits: &dyn CapLimits,
    ) -> (Admission, Vec<Decision>) {
        let duplicate = request.lane_thread().is_some_and(|thread| {
            let waiting = self.state.tickets.iter().map(|(_, request)| request);
            waiting
                .chain(self.state.reservations.values())
                .any(|other| other.lane_thread() == Some(thread))
        });
        if duplicate {
            return (Admission::Refused(Refusal::Duplicate), Vec::new());
        }
        let Ok(project) = limits.project(request.project()) else {
            return (Admission::Refused(Refusal::SettingsUnavailable), Vec::new());
        };
        let refusable = request.lane_thread().is_some() && project.at_cap == CloudAtCap::Refuse;
        let own = TicketId(self.issue_id());
        self.state.tickets.push((own, request));
        let mut admission = None;
        let mut decisions = self.pass(limits);
        decisions.retain(|decision| match *decision {
            Decision::Granted {
                ticket,
                reservation,
            } if ticket == own => {
                admission = Some(Admission::Granted(reservation));
                false
            }
            Decision::Refused { ticket, reason } if ticket == own => {
                admission = Some(Admission::Refused(reason));
                false
            }
            _ => true,
        });
        let admission = admission.unwrap_or_else(|| {
            if refusable {
                self.cancel(own);
                Admission::Refused(Refusal::AtCap)
            } else {
                Admission::Queued(own)
            }
        });
        (admission, decisions)
    }

    pub fn release_reservation(
        &mut self,
        id: ReservationId,
        limits: &dyn CapLimits,
    ) -> Vec<Decision> {
        self.state.reservations.remove(&id);
        self.pass(limits)
    }

    /// Withdraws a waiting request; false if it was not waiting.
    pub fn cancel(&mut self, ticket: TicketId) -> bool {
        let waiting = self.state.tickets.len();
        self.state.tickets.retain(|(other, _)| *other != ticket);
        self.state.tickets.len() != waiting
    }

    /// Passes over the queue, for a change of the settings.
    pub fn reevaluate(&mut self, limits: &dyn CapLimits) -> Vec<Decision> {
        self.pass(limits)
    }

    /// Stops counting one obligation of unknown outcome. Nothing else changes: what runs or is
    /// reserved stays counted.
    ///
    /// # Errors
    /// No obligation has exactly this id, it is in flight, or it is already waived.
    pub fn waive(
        &mut self,
        id: &ObligationId,
        waiver: Waiver,
        limits: &dyn CapLimits,
    ) -> Result<(WaiveReport, Vec<Decision>), WaiveError> {
        self.state.waive(id, waiver)?;
        let still_counted = self.state.obligations.get(id).is_some_and(|obligation| {
            self.state
                .tally()
                .contains_key(&obligation_key(id, obligation))
        });
        Ok((WaiveReport { still_counted }, self.pass(limits)))
    }

    /// Whether the environment is counted, that is, holds a slot.
    #[must_use]
    pub fn holds_slot(&self, env: &EnvKey) -> bool {
        self.state.tally().contains_key(&CountKey::Env(env))
    }

    #[must_use]
    pub fn usage(&self) -> Usage {
        let tally = self.state.tally();
        let mut projects = BTreeMap::new();
        for project in tally.values().flatten() {
            *projects.entry((*project).clone()).or_insert(0) += 1;
        }
        Usage {
            total: tally.len(),
            projects,
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> CapSnapshot {
        self.state.clone()
    }

    fn issue_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn pass(&mut self, limits: &dyn CapLimits) -> Vec<Decision> {
        let mut decisions = Vec::new();
        let mut waiting = Vec::new();
        for (ticket, request) in std::mem::take(&mut self.state.tickets) {
            match limits.project(request.project()) {
                Ok(limit) => waiting.push((ticket, request, limit)),
                Err(LimitsUnavailable) => decisions.push(Decision::Refused {
                    ticket,
                    reason: Refusal::SettingsUnavailable,
                }),
            }
        }
        let user = limits.user();
        let mut full = false;
        for (ticket, request, limit) in waiting {
            if !full {
                let reservation = ReservationId(self.next_id + 1);
                match self.state.fit(reservation, &request, user, limit) {
                    Fit::Yes => {
                        self.issue_id();
                        self.state.reservations.insert(reservation, request);
                        decisions.push(Decision::Granted {
                            ticket,
                            reservation,
                        });
                        continue;
                    }
                    Fit::OverUser => full = true,
                    Fit::OverProject => {}
                }
            }
            self.state.tickets.push((ticket, request));
        }
        decisions
    }
}

#[cfg(test)]
mod tests;
