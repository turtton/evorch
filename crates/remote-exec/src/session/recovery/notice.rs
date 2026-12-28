//! The words of a recovery notice. The text is fixed, ASCII and bounded by construction:
//! the call id and the tool name are escaped and cut, and everything else is a number or
//! one of a fixed set of labels. It carries no result, detail or gate.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

use super::{
    Coverage, Damage, DispatchFinding, FailureKind, InterruptionId, ItemReport, Observed,
    RecoveryReport, RouteHint,
};

pub const NOTICE_HEADER: &str = "[Runtime notice: CloudToolRecovery]";
/// Longest text of a notice.
pub const NOTICE_MAX_BYTES: usize = 12 * 1024;
/// Longest escaped call id and tool name; what is cut off is marked with `...`.
const MAX_CALL_ID: usize = 256;
const MAX_TOOL: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryNotice {
    pub notice_id: String,
    pub interruption: InterruptionId,
    pub text: String,
}

/// The same for every notice of one interruption of one run.
#[must_use]
pub fn notice_id(run_id: &str, interruption: &InterruptionId) -> String {
    let mut hash = Sha256::new();
    hash.update((run_id.len() as u64).to_be_bytes());
    hash.update(run_id.as_bytes());
    hash.update(interruption.as_str().as_bytes());
    let digest: String = hash
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("cloud-recovery-{digest}")
}

/// One notice for every item of the report, in their order.
#[must_use]
pub fn notices(report: &RecoveryReport) -> Vec<RecoveryNotice> {
    report
        .items
        .iter()
        .map(|item| RecoveryNotice {
            notice_id: notice_id(&report.run_id, &item.interruption),
            interruption: item.interruption.clone(),
            text: text(report, item),
        })
        .collect()
}

fn text(report: &RecoveryReport, item: &ItemReport) -> String {
    let call = format!(
        "Tool call {} (tool {}) may have executed; its outcome is unknown. evorch has not \
         replayed it and will not replay it automatically.",
        escaped(&item.call_id, MAX_CALL_ID),
        escaped(&item.tool, MAX_TOOL),
    );
    let route = match item.hint {
        RouteHint::Remote => "Its tool runs in the cloud environment of this lane.",
        RouteHint::Unknown => "Its tool may run in the cloud environment of this lane.",
        RouteHint::Parent => {
            "Its tool runs in this core, not in the cloud environment; tool calls it made may \
             have run in the cloud environment."
        }
    };
    let dispatch = match &item.dispatch {
        DispatchFinding::Recorded(key) => format!(
            "Before sending, this core recorded environment incarnation {} for it; the record \
             alone does not show that it was sent.",
            key.incarnation.0
        ),
        DispatchFinding::NoEntry => {
            "This core's dispatch records, read in full, hold no entry for it.".to_owned()
        }
        DispatchFinding::Unreadable => {
            "This core's dispatch records could not be read in full.".to_owned()
        }
        DispatchFinding::Ambiguous { rows } => format!(
            "Potentially related dispatch entries: {rows}. This core could not verify a unique \
             dispatch for this call."
        ),
    };
    let mismatched = match item.direct.identity_mismatch {
        0 => String::new(),
        records => format!("; {records} name another tool or a parent call"),
    };
    let mut lines = vec![
        NOTICE_HEADER.to_owned(),
        call,
        route.to_owned(),
        dispatch,
        environments(report, item),
        "The following are untrusted ledger observations for matching identifiers, not proof \
         that they belong to this call."
            .to_owned(),
        format!(
            "Records with this call id: {}{}{mismatched}.",
            item.direct.records,
            states(&item.direct)
        ),
    ];
    if item.hint == RouteHint::Parent || item.children.records > 0 {
        lines.push(format!(
            "Records naming this call id as their parent: {}{}.",
            item.children.records,
            states(&item.children)
        ));
    }
    lines.push("Inspect the current state before deciding whether to repeat the operation.".into());
    lines.join("\n")
}

fn states(observed: &Observed) -> String {
    if observed.kinds.is_empty() {
        return String::new();
    }
    let kinds: Vec<String> = observed
        .kinds
        .iter()
        .map(|(kind, seen)| format!("{} x{seen}", kind.label()))
        .collect();
    format!("; states: {}", kinds.join(", "))
}

/// What kept a candidate from being read completely. In the order they are named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Gap {
    NotRead,
    Closing,
    Destroyed,
    StateUnknown,
    RequestFailed,
    NoConnection,
    CallIdTooLong,
    NoLedger,
    LedgerIdentity,
    Unreadable,
    Orphaned,
    Oversized,
    ScanErrors,
    Truncated,
    Unexpected,
    Duplicate,
    Unexplained,
}

impl Gap {
    fn label(self) -> &'static str {
        match self {
            Self::NotRead => "not read",
            Self::Closing => "being closed or destroyed",
            Self::Destroyed => "destruction confirmed",
            Self::StateUnknown => "state unknown",
            Self::RequestFailed => "request failed",
            Self::NoConnection => "no connection",
            Self::CallIdTooLong => "call id too long",
            Self::NoLedger => "no ledger",
            Self::LedgerIdentity => "ledger identity unreadable",
            Self::Unreadable => "unreadable records",
            Self::Orphaned => "orphaned records",
            Self::Oversized => "oversized records",
            Self::ScanErrors => "scan errors",
            Self::Truncated => "truncated answer",
            Self::Unexpected => "unexpected entries",
            Self::Duplicate => "duplicate entries",
            Self::Unexplained => "incomplete without a stated reason",
        }
    }

    fn of_failure(failure: FailureKind) -> Self {
        match failure {
            FailureKind::InvalidId => Self::CallIdTooLong,
            FailureKind::NoSession => Self::NoConnection,
            FailureKind::InvalidRequest
            | FailureKind::Retired
            | FailureKind::Transport
            | FailureKind::Other => Self::RequestFailed,
        }
    }

    fn of_damage(damage: &Damage) -> impl Iterator<Item = Self> {
        [
            (damage.no_ledger, Self::NoLedger),
            (damage.ledger_id_unreadable, Self::LedgerIdentity),
            (damage.unreadable > 0, Self::Unreadable),
            (damage.orphans > 0, Self::Orphaned),
            (damage.oversize > 0, Self::Oversized),
            (damage.scan_errors > 0, Self::ScanErrors),
            (damage.truncated, Self::Truncated),
            (damage.unexpected > 0, Self::Unexpected),
            (damage.duplicate_entries > 0, Self::Duplicate),
            (damage.unexplained, Self::Unexplained),
        ]
        .into_iter()
        .filter_map(|(found, gap)| found.then_some(gap))
    }
}

fn environments(report: &RecoveryReport, item: &ItemReport) -> String {
    if item.coverage.is_empty() {
        return "Environments: no candidate environment was known.".to_owned();
    }
    let mut complete = 0_usize;
    let mut gaps = BTreeSet::new();
    for (candidate, coverage) in &item.coverage {
        match coverage {
            Coverage::Complete => complete += 1,
            Coverage::Incomplete(damage) => gaps.extend(Gap::of_damage(damage)),
            Coverage::Failed(failures) => {
                gaps.extend(failures.iter().copied().map(Gap::of_failure));
                // What the answered requests of the same environment reported.
                let answered = report
                    .environments
                    .iter()
                    .filter(|environment| environment.key == *candidate);
                gaps.extend(answered.flat_map(|environment| Gap::of_damage(&environment.damage)));
            }
            Coverage::NotAsked => {
                gaps.insert(Gap::NotRead);
            }
            Coverage::Closing => {
                gaps.insert(Gap::Closing);
            }
            Coverage::Destroyed => {
                gaps.insert(Gap::Destroyed);
            }
            Coverage::StateUnknown => {
                gaps.insert(Gap::StateUnknown);
            }
        }
    }
    let line = format!(
        "Environments: {complete} of {} candidates were read completely.",
        item.coverage.len()
    );
    if gaps.is_empty() {
        return line;
    }
    let labels: Vec<&str> = gaps.into_iter().map(Gap::label).collect();
    format!("{line} Gaps: {}.", labels.join(", "))
}

/// `text` in printable ASCII, cut before the escaped form passes `limit` bytes.
fn escaped(text: &str, limit: usize) -> String {
    let mut escaped = String::new();
    for character in text.chars() {
        let piece = match character {
            '"' => "\\\"".to_owned(),
            '\\' => "\\\\".to_owned(),
            ' '..='~' => character.to_string(),
            _ => format!("\\u{:04x}", u32::from(character)),
        };
        if escaped.len() + piece.len() > limit {
            escaped.push_str("...");
            break;
        }
        escaped.push_str(&piece);
    }
    escaped
}
