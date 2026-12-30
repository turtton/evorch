//! What the persisted cloud ledger ([`storage::cloud_ledger`]) means for the environment cap,
//! and how a human waiver gets into it (ADR 0056).
//!
//! [`plan_restore`] turns the rows of one restore into events of [`crate::cap`], each on its
//! own, and [`apply_restore`] applies them one by one, so a row that cannot be read or applied
//! is reported and does not stop the others. A start stays counted until a readable record
//! resolves it.
//!
//! # Caller contract
//! - Apply a restore before recording or sending any start. When the restore fails or is
//!   refused, start nothing.
//! - Send a start only after its record is committed.
//! - Call [`CapBook::waive`] only with a waiver [`record_waiver`] returned, so that the waiver
//!   is committed first.

use std::collections::BTreeMap;
use std::fmt;

use cloud::EnvironmentName;
use config::CloudProviderKind;
use storage::cloud_ledger::{
    CloudBindingRead, CloudRestore, Epoch, IncarnationRead, OutcomeRead, ProviderTag, RestoreMark,
    StartKindTag, StartRead, StartState, WaiverProvenance, WaiverRead, WaiverRecord, WaiverRefusal,
    WaiverSurface, WaiverTarget, start_state,
};
use storage::{StorageError, StorageHandle};

use crate::cap::{
    Attribution, CapBook, CapLimits, Decision, EnvKey, Event, EventError, HumanActor, ObligationId,
    OpId, OpRef, ProjectKey, RowToken, StartKind, ThreadKey, WaiveError, Waiver,
};

#[cfg(test)]
mod tests;

const ROW_TOKEN_PREFIX: &str = "cloud-op-";
const CLIENT_ID_MAX_CHARS: usize = 256;

/// The token of the start whose record cannot be read.
#[must_use]
pub fn row_token(op_id: u64) -> RowToken {
    RowToken(format!("{ROW_TOKEN_PREFIX}{op_id}"))
}

/// The operation ID of a token, exactly as [`row_token`] writes it.
#[must_use]
pub fn parse_row_token(token: &RowToken) -> Option<u64> {
    let op_id = token.0.strip_prefix(ROW_TOKEN_PREFIX)?.parse().ok()?;
    (row_token(op_id) == *token).then_some(op_id)
}

/// The record an event was made from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Start { op_id: u64 },
    Waiver { waiver_id: u64 },
}

/// Something of the ledger that was not restored as recorded; to be shown to a person.
///
/// An ID is `None` when what is stored cannot be read as one, or is not safe to name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerIssue {
    UnreadableBinding {
        thread_id: Option<String>,
    },
    UnreadableIncarnation {
        thread_id: Option<String>,
    },
    UnreadableStart {
        token: RowToken,
        thread_id: Option<String>,
        /// False when a readable outcome resolved the start.
        counted: bool,
    },
    /// The outcome resolves nothing.
    UnreadableOutcome {
        op_id: Option<u64>,
    },
    /// The waiver waives nothing; the start can be waived again.
    UnreadableWaiver {
        waiver_id: Option<u64>,
        op_id: Option<u64>,
    },
    UnreadableRestore {
        epoch: Epoch,
    },
    /// The book refused the event, for example a waiver of another incarnation.
    EventRejected {
        origin: Origin,
        error: EventError,
    },
}

/// The events of one restore. Obligations are applied before waivers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestorePlan {
    pub mark: RestoreMark,
    pub obligations: Vec<(Origin, Event)>,
    /// In the order the waivers were given.
    pub waivers: Vec<(Origin, Event)>,
    pub issues: Vec<LedgerIssue>,
}

/// Converts every row of a restore, each on its own. Binding, incarnation and restore rows
/// that cannot be read are only reported.
#[must_use]
pub fn plan_restore(restore: &CloudRestore) -> RestorePlan {
    let ledger = &restore.ledger;
    let mut issues = Vec::new();
    for binding in &ledger.bindings {
        if let CloudBindingRead::Unreadable { thread_id } = binding {
            issues.push(LedgerIssue::UnreadableBinding {
                thread_id: thread_id.clone(),
            });
        }
    }
    for incarnation in &ledger.incarnations {
        if let IncarnationRead::Unreadable { thread_id } = incarnation {
            issues.push(LedgerIssue::UnreadableIncarnation {
                thread_id: thread_id.clone(),
            });
        }
    }

    let mut outcomes: BTreeMap<u64, Vec<OutcomeRead>> = BTreeMap::new();
    for outcome in &ledger.outcomes {
        match outcome {
            OutcomeRead::Readable(record) => {
                outcomes
                    .entry(record.op_id)
                    .or_default()
                    .push(outcome.clone());
            }
            OutcomeRead::Unreadable { op_id } => {
                issues.push(LedgerIssue::UnreadableOutcome { op_id: *op_id });
            }
        }
    }
    // The epoch of a start only tells in-flight from unknown; both are unresolved.
    let resolved = |op_id: u64| {
        let outcomes = outcomes.get(&op_id).map_or(&[][..], Vec::as_slice);
        matches!(
            start_state(op_id, None, outcomes, restore.mark.epoch),
            StartState::Resolved(_)
        )
    };

    let mut obligations = Vec::new();
    for start in &ledger.starts {
        match start {
            StartRead::Readable(record) => {
                if resolved(record.op_id) {
                    continue;
                }
                let event = Event::StartRestored {
                    op: op_ref(
                        &record.thread_id,
                        record.incarnation,
                        record.op_id,
                        record.kind,
                    ),
                    env: env_key(record.provider, &record.env_name),
                    attribution: Attribution::Project(ProjectKey(record.project_key.clone())),
                };
                obligations.push((
                    Origin::Start {
                        op_id: record.op_id,
                    },
                    event,
                ));
            }
            StartRead::Unreadable {
                op_id,
                thread_id,
                env,
                project_key,
            } => {
                let token = row_token(*op_id);
                let counted = !resolved(*op_id);
                if counted {
                    let event = Event::UnreadableRow {
                        token: token.clone(),
                        env: env
                            .as_ref()
                            .and_then(|(provider, name)| env_key(*provider, name)),
                        attribution: project_key.clone().map_or(Attribution::Uncertain, |key| {
                            Attribution::Project(ProjectKey(key))
                        }),
                    };
                    obligations.push((Origin::Start { op_id: *op_id }, event));
                }
                issues.push(LedgerIssue::UnreadableStart {
                    token,
                    thread_id: thread_id.clone(),
                    counted,
                });
            }
        }
    }

    let mut records = Vec::new();
    for waiver in &ledger.waivers {
        match waiver {
            WaiverRead::Readable(record) => records.push(record),
            WaiverRead::Unreadable { waiver_id, op_id } => {
                issues.push(LedgerIssue::UnreadableWaiver {
                    waiver_id: *waiver_id,
                    op_id: *op_id,
                });
            }
        }
    }
    records.sort_by_key(|record| (record.at_ns, record.waiver_id));
    // A waiver of a resolved start is history. One that names no obligation is left to the
    // book to refuse.
    let waivers = records
        .into_iter()
        .filter(|record| !resolved(record.target.op_id()))
        .map(|record| {
            let event = Event::WaiverRestored {
                id: obligation_id(&record.target),
                waiver: waiver_of(record),
            };
            (
                Origin::Waiver {
                    waiver_id: record.waiver_id,
                },
                event,
            )
        })
        .collect();

    issues.extend(
        ledger
            .unreadable_restores
            .iter()
            .map(|epoch| LedgerIssue::UnreadableRestore { epoch: *epoch }),
    );
    RestorePlan {
        mark: restore.mark,
        obligations,
        waivers,
        issues,
    }
}

/// What applying a restore decided about waiting requests, and everything to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReport {
    pub decisions: Vec<Decision>,
    /// Those of the plan, then the events the book refused.
    pub issues: Vec<LedgerIssue>,
}

/// Applies the obligations and then the waivers, one event at a time.
pub fn apply_restore(
    book: &mut CapBook,
    plan: RestorePlan,
    limits: &dyn CapLimits,
) -> RestoreReport {
    let mut decisions = Vec::new();
    let mut issues = plan.issues;
    for (origin, event) in plan.obligations.into_iter().chain(plan.waivers) {
        match book.apply(vec![event], limits) {
            Ok(decided) => decisions.extend(decided),
            Err(error) => issues.push(LedgerIssue::EventRejected { origin, error }),
        }
    }
    RestoreReport { decisions, issues }
}

/// A surface of this core a person can act on. A federated peer is not one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumanSurface {
    Desktop,
    Web,
    Cli,
}

/// A person who may waive, as authenticated by a local surface (ADR 0056).
///
/// Only the ingress of such a surface may make one; an answer of an agent or a lead and a
/// federated peer must not.
///
/// ```
/// use cloud_lanes::ledger::{HumanSurface, HumanWaiver};
///
/// assert!(HumanWaiver::new(HumanSurface::Cli, "client".into()).is_ok());
/// ```
///
/// It cannot be written out without the check of the client:
///
/// ```compile_fail,E0451
/// use cloud_lanes::ledger::{HumanSurface, HumanWaiver};
///
/// let _ = HumanWaiver {
///     surface: HumanSurface::Cli,
///     client_id: String::new(),
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanWaiver {
    surface: HumanSurface,
    client_id: String,
}

impl HumanWaiver {
    /// # Errors
    /// `client_id` does not have 1 to 256 characters.
    pub fn new(surface: HumanSurface, client_id: String) -> Result<Self, InvalidClient> {
        if client_id.is_empty() || client_id.chars().count() > CLIENT_ID_MAX_CHARS {
            return Err(InvalidClient);
        }
        Ok(Self { surface, client_id })
    }

    /// Who is recorded with what this person asked for.
    pub(crate) fn provenance(&self) -> WaiverProvenance {
        WaiverProvenance {
            surface: match self.surface {
                HumanSurface::Desktop => WaiverSurface::Desktop,
                HumanSurface::Web => WaiverSurface::Web,
                HumanSurface::Cli => WaiverSurface::Cli,
            },
            client_id: self.client_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidClient;

impl fmt::Display for InvalidClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the client id must have 1 to 256 characters")
    }
}

impl std::error::Error for InvalidClient {}

/// Commits the waiver of exactly this obligation, whose outcome is unknown. The book is not
/// changed; pass the returned waiver to [`CapBook::waive`].
///
/// # Errors
/// The outer error is a failure of the storage. The inner one refuses the waiver: no start has
/// exactly this id or it is resolved, it is in flight, or it is already waived.
pub fn record_waiver(
    store: &StorageHandle,
    by: &HumanWaiver,
    id: &ObligationId,
    at_ns: i64,
) -> Result<Result<Waiver, WaiveError>, StorageError> {
    let Some(target) = waiver_target(id) else {
        return Ok(Err(WaiveError::NotFound));
    };
    Ok(
        match store.record_cloud_waiver(target, by.provenance(), at_ns)? {
            Ok(record) => Ok(waiver_of(&record)),
            Err(WaiverRefusal::NotFound) => Err(WaiveError::NotFound),
            Err(WaiverRefusal::NotWaivable) => Err(WaiveError::NotWaivable),
            Err(WaiverRefusal::AlreadyWaived(_)) => Err(WaiveError::AlreadyWaived),
        },
    )
}

/// `None` when the environment name is not one; the obligation then counts on its own.
pub(crate) fn env_key(provider: ProviderTag, name: &str) -> Option<EnvKey> {
    let provider = match provider {
        ProviderTag::Fly => CloudProviderKind::Fly,
        ProviderTag::Local => CloudProviderKind::Local,
    };
    let name = EnvironmentName::new(name).ok()?;
    Some(EnvKey { provider, name })
}

fn op_ref(thread_id: &str, incarnation: u32, op_id: u64, kind: StartKindTag) -> OpRef {
    OpRef {
        thread: ThreadKey(thread_id.to_owned()),
        incarnation,
        op: OpId(op_id),
        kind: match kind {
            StartKindTag::Create => StartKind::Create,
            StartKindTag::Fork => StartKind::Fork,
            StartKindTag::Wake => StartKind::Wake,
        },
    }
}

fn obligation_id(target: &WaiverTarget) -> ObligationId {
    match target {
        WaiverTarget::Start {
            thread_id,
            incarnation,
            op_id,
            kind,
        } => ObligationId::Start(op_ref(thread_id, *incarnation, *op_id, *kind)),
        WaiverTarget::Row { op_id } => ObligationId::Unreadable(row_token(*op_id)),
    }
}

/// `None` for a token no start can have.
fn waiver_target(id: &ObligationId) -> Option<WaiverTarget> {
    Some(match id {
        ObligationId::Start(op) => WaiverTarget::Start {
            thread_id: op.thread.0.clone(),
            incarnation: op.incarnation,
            op_id: op.op.0,
            kind: match op.kind {
                StartKind::Create => StartKindTag::Create,
                StartKind::Fork => StartKindTag::Fork,
                StartKind::Wake => StartKindTag::Wake,
            },
        },
        ObligationId::Unreadable(token) => WaiverTarget::Row {
            op_id: parse_row_token(token)?,
        },
    })
}

fn waiver_of(record: &WaiverRecord) -> Waiver {
    let surface = match record.by.surface {
        WaiverSurface::Desktop => "desktop",
        WaiverSurface::Web => "web",
        WaiverSurface::Cli => "cli",
    };
    Waiver {
        by: HumanActor {
            surface: surface.to_owned(),
            client: record.by.client_id.clone(),
        },
        at_ns: record.at_ns,
    }
}
