//! What the stored dispatch rows of a run say to recovery (ADR 0056 §10).

use cloud::EnvironmentId;
use remote_exec::session::recovery::{InterruptionId, JournalRow, JournalView};
use remote_exec::session::{DispatchEntry, Incarnation, SessionKey};
use storage::StorageError;
use storage::cloud_ledger::{CloudDispatch, CloudDispatchRead};

#[cfg(test)]
#[path = "view_tests.rs"]
mod tests;

/// The journal of one run as far as it can be read. A failed read makes a journal that is not
/// there, which is not the same as an empty one.
#[must_use]
pub fn journal_view(read: Result<Vec<CloudDispatchRead>, StorageError>) -> JournalView {
    let Ok(reads) = read else {
        return JournalView::default();
    };
    let mut view = JournalView {
        available: true,
        ..JournalView::default()
    };
    for read in reads {
        let row = match read {
            CloudDispatchRead::Readable(row) => journal_row(row),
            CloudDispatchRead::Unreadable { .. } => None,
        };
        match row {
            Some(row) => view.rows.push(row),
            None => view.unreadable_rows = view.unreadable_rows.saturating_add(1),
        }
    }
    view
}

/// `None` when the stored interruption is not one the host can have issued.
fn journal_row(row: CloudDispatch) -> Option<JournalRow> {
    Some(JournalRow {
        interruption: Some(InterruptionId::new(row.interruption)?),
        entry: DispatchEntry {
            record_id: row.record_id,
            key: SessionKey {
                env: EnvironmentId::new(row.env_id),
                incarnation: Incarnation(row.incarnation),
            },
            run_id: row.run_id,
            call_id: row.call_id,
            parent_call_id: row.parent_call_id,
            tool: row.tool,
        },
    })
}
