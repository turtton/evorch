use std::sync::{Arc, Mutex, Weak};

use sandbox::upload::UploadBatch;

use super::AgentError;

/// Retains staged files for one browser generation. Page handles cannot
/// outlive the generation's authority to accept new copies.
#[derive(Default)]
pub struct UploadOwner(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    retired: bool,
    batches: Vec<UploadBatch>,
}

#[derive(Clone)]
pub(super) struct UploadInbox(Weak<Mutex<State>>);

impl UploadOwner {
    pub(super) fn inbox(&self) -> UploadInbox {
        UploadInbox(Arc::downgrade(&self.0))
    }

    pub(super) fn retire(&self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retired = true;
    }

    /// Release the copies only after the browser has been confirmed reaped.
    pub fn confirmed_reap(&self) {
        let batches = {
            let mut state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.retired = true;
            std::mem::take(&mut state.batches)
        };
        drop(batches);
    }
}

impl Drop for UploadOwner {
    fn drop(&mut self) {
        let batches = {
            let mut state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.retired = true;
            std::mem::take(&mut state.batches)
        };
        if !batches.is_empty() {
            tracing::error!(
                uploads = batches.len(),
                "browser reap unconfirmed; retaining upload copies"
            );
        }
        for batch in batches {
            batch.keep();
        }
    }
}

impl UploadInbox {
    pub(super) fn retain(&self, batch: UploadBatch) -> Result<(), AgentError> {
        let owner = self.0.upgrade().ok_or_else(Self::unavailable)?;
        let mut state = owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.retired {
            return Err(Self::unavailable());
        }
        state.batches.push(batch);
        Ok(())
    }

    pub(super) fn unavailable() -> AgentError {
        AgentError::Refused("upload page has no active browser owner".into())
    }
}
