//! What the caller holds of an exec task.

use async_trait::async_trait;
use tokio::sync::{oneshot, watch};

use crate::{CloudError, ExecControl, ExecOutcome};

/// Dropping it cancels the exec, as `kill` does: the task sees the sender go.
pub(super) struct FlyExecControl {
    pub(super) outcome: watch::Receiver<Option<ExecOutcome>>,
    pub(super) cancel: Option<oneshot::Sender<()>>,
}

#[async_trait]
impl ExecControl for FlyExecControl {
    async fn wait(&mut self) -> Result<ExecOutcome, CloudError> {
        Ok(self
            .outcome
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|outcome| *outcome)
            .unwrap_or(ExecOutcome::TransportEnded))
    }

    fn kill(&mut self) -> Result<(), CloudError> {
        if let Some(cancel) = self.cancel.take() {
            // A task that already ended has its outcome.
            let _ = cancel.send(());
        }
        Ok(())
    }
}
