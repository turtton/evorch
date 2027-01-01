//! Whether this build can read a stored lane notice and match it to its records. The rows are
//! only judged, never changed.
use rusqlite::{Row, types::FromSql};

use super::*;

/// The columns of the notice `n` that [`classify_lane_row`] judges, in the order
/// [`LaneRowColumns::read`] reads them.
pub(crate) const LANE_ROW_COLUMNS: &str = "n.notification_id,n.lane_id,n.event_kind,n.source_thread_id,n.destination_thread_id,n.management_revision,n.payload";

/// A lane notice as its outbox row holds it; a column that does not decode is `None`.
pub(crate) struct LaneRowColumns {
    pub(crate) notification_id: Option<String>,
    pub(crate) lane_id: Option<String>,
    pub(crate) event_kind: Option<String>,
    pub(crate) source_thread_id: Option<String>,
    pub(crate) destination_thread_id: Option<String>,
    pub(crate) management_revision: Option<u64>,
    pub(crate) payload: Option<String>,
}

impl LaneRowColumns {
    /// Reads [`LANE_ROW_COLUMNS`] selected from column `first` on.
    pub(crate) fn read(row: &Row<'_>, first: usize) -> Result<Self, StorageError> {
        Ok(Self {
            notification_id: column(row, first)?,
            lane_id: column(row, first + 1)?,
            event_kind: column(row, first + 2)?,
            source_thread_id: column(row, first + 3)?,
            destination_thread_id: column(row, first + 4)?,
            management_revision: column(row, first + 5)?,
            payload: column(row, first + 6)?,
        })
    }
}

/// The instruction ledger entry a notice row is linked to.
pub(crate) struct LaneLedgerLink {
    pub(crate) lane_id: Option<String>,
    pub(crate) instruction_seq: Option<u64>,
    /// The thread of the entry's lane, which is where an instruction is addressed.
    pub(crate) lane_thread_id: Option<String>,
}

impl LaneLedgerLink {
    /// Reads, from column `first` on, whether the row has a ledger entry and then the entry's
    /// lane ID, its sequence number and its lane's thread.
    pub(crate) fn read(row: &Row<'_>, first: usize) -> Result<Option<Self>, StorageError> {
        if !row.get::<_, bool>(first)? {
            return Ok(None);
        }
        Ok(Some(Self {
            lane_id: column(row, first + 1)?,
            instruction_seq: column(row, first + 2)?,
            lane_thread_id: column::<Option<String>>(row, first + 3)?.flatten(),
        }))
    }
}

/// `None` for a column that does not decode; any other failure is the database's.
pub(crate) fn column<T: FromSql>(row: &Row<'_>, index: usize) -> Result<Option<T>, StorageError> {
    match row.get(index) {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            let error = StorageError::from(error);
            if error.is_data_decode_error() {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

/// The first problem of a row, in the order `Unreadable`, `UnknownKind`, `Mismatch`; `None` for
/// a row this build reads. A failure here is a fact about this one row, never an error: one bad
/// row must not fail a listing of many.
pub(crate) fn classify_lane_row(
    row: &LaneRowColumns,
    ledger: Option<&LaneLedgerLink>,
) -> Option<LaneNoticeProblem> {
    read_lane_row(row, ledger).err()
}

/// The notice of a row this build reads, or the row's first problem.
pub(crate) fn read_lane_row(
    row: &LaneRowColumns,
    ledger: Option<&LaneLedgerLink>,
) -> Result<LaneNotification, LaneNoticeProblem> {
    let LaneRowColumns {
        notification_id: Some(notification_id),
        lane_id: Some(lane_id),
        event_kind: Some(event_kind),
        source_thread_id: Some(source),
        destination_thread_id: Some(destination),
        management_revision: Some(revision),
        payload: Some(payload),
    } = row
    else {
        return Err(LaneNoticeProblem::Unreadable);
    };
    let Ok(notice) = parse::<LaneNotification>(payload) else {
        return Err(LaneNoticeProblem::Unreadable);
    };
    if !KNOWN_LANE_EVENT_KINDS.contains(&event_kind.as_str()) {
        return Err(LaneNoticeProblem::UnknownKind);
    }
    let columns_match = notice.notification_id == *notification_id
        && notice.lane_id == *lane_id
        && notice.source_thread_id == *source
        && notice.destination_thread_id == *destination
        && notice.management_revision == *revision
        && semantic(&notice.kind).is_ok_and(|(kind, _)| kind == event_kind)
        // The claim compares the stored bytes with the notice written back.
        && json(&notice).is_ok_and(|written| written == *payload);
    let ledger_matches = if ledger.is_some() || event_kind == "instruction" {
        matches!(
            (&notice.kind, ledger),
            (LaneNotificationKind::Instruction { instruction_seq }, Some(entry))
                if event_kind == "instruction"
                    && entry.instruction_seq == Some(*instruction_seq)
                    && entry.lane_id.as_ref() == Some(lane_id)
                    && entry.lane_thread_id.as_ref() == Some(destination)
        )
    } else {
        true
    };
    if columns_match && ledger_matches {
        Ok(notice)
    } else {
        Err(LaneNoticeProblem::Mismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn the_known_kinds_are_exactly_the_kinds_that_are_written() {
        let text = || "id".to_owned();
        let kinds = [
            LaneNotificationKind::Question {
                question_id: text(),
                routing_revision: 1,
            },
            LaneNotificationKind::Answer {
                question_id: text(),
                routing_revision: 1,
            },
            LaneNotificationKind::UserAnswered {
                question_id: text(),
                routing_revision: 1,
            },
            LaneNotificationKind::Ready {
                revision: None,
                request_revision: 1,
            },
            LaneNotificationKind::Failed {
                episode: text(),
                revision: None,
            },
            LaneNotificationKind::Closed { close_id: text() },
            LaneNotificationKind::Nudge { episode_id: text() },
            LaneNotificationKind::Milestone,
            LaneNotificationKind::Intervention { input_id: text() },
            LaneNotificationKind::Instruction { instruction_seq: 1 },
            LaneNotificationKind::Handover {
                report_seq: 1,
                status: crate::lanes::LaneStatus::Ready,
                needs_human: false,
                summary: text(),
            },
            LaneNotificationKind::InstructionsWithdrawn {
                withdrawn_instructions: 1,
                cause: WithdrawalCause::ManagementChange,
                change_revision: 2,
            },
        ];
        let written: BTreeSet<_> = kinds.iter().map(|kind| semantic(kind).unwrap().0).collect();
        assert_eq!(written.len(), kinds.len());
        assert_eq!(
            written,
            KNOWN_LANE_EVENT_KINDS
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        );
    }
}
