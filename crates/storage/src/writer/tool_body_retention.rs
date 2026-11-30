//! Maintenance-only rewrite. The memory-only seal is held for commit, not the
//! writer queue wait, eligibility checks, or bounded rewrite.
#[cfg(test)]
#[path = "tool_body_retention_tests.rs"]
mod tests;
use super::WriterState;
use crate::{
    StorageError, WriterLeases,
    thread_retention::{
        online::CommitFence,
        tool_bodies::{Progress, Request},
    },
};
pub(super) fn retain(
    state: &mut WriterState,
    leases: &WriterLeases,
    request: &Request,
    fence: &dyn CommitFence,
) -> Result<Progress, StorageError> {
    leases.validate_archive_identity(
        &state.config.db_path,
        std::path::Path::new(&request.binding.ownership_root),
    )?;
    let tx = super::immediate_transaction(&state.conn)?;
    let result = crate::repo::event::tool_body_retention::apply(&tx, request)?;
    if result.changed != 0 {
        let Some(seal) = fence.try_seal() else {
            tx.rollback()?;
            return Ok(Progress {
                after_event: request.after_event,
                hold: Some("AdmissionChanged"),
                ..Default::default()
            });
        };
        tx.commit()?;
        // No tombstones to publish: this transaction only rewrote display bodies.
        drop(seal);
        // Preserve the warn-only lane's once-per-day warning marker.
        state.accounting = state.accounting.invalidated();
    } else {
        tx.commit()?;
    }
    Ok(result)
}
