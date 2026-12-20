//! The worker sees the entire read-only clone including its bare origin.
//! Only its confirmed, length-checked response can become evaluation evidence.
use super::*;
use sandbox::{SandboxConfig, SpawnLedger, exec::ProcessSpec, platform};
use std::sync::Arc;
use windows_security::measurement::{Baseline, MAX_OUTPUT};

#[derive(Debug, Clone)]
pub(in crate::workspace) struct Binding {
    checkout: Arc<Directory>,
    baseline: Baseline,
}

impl Preparation<'_> {
    pub(in crate::workspace) fn bind(self, start: &str) -> io::Result<Binding> {
        let baseline = Baseline::capture(self.checkout.path(), start)?;
        self.check_deadline()?;
        Ok(Binding {
            checkout: Arc::new(self.checkout),
            baseline,
        })
    }
}

impl Workspace {
    /// Measure the exact directory pinned during preparation, under an
    /// independent ledger so measurement cannot revive a stopped agent.
    pub async fn measure(
        &self,
        ledger: &SpawnLedger,
        cancel: &crate::driver::CancelSignal,
    ) -> io::Result<WorkspaceResult> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        let Binding { checkout, baseline } = self.binding.clone();
        let owner = ledger.clone();
        let launch = tokio::task::spawn_blocking(move || {
            let config = SandboxConfig::new(checkout.path().to_owned())
                .isolate_processes()
                .without_tool_caches();
            platform::detect_owned(config, &owner)?
                .prepare_process(ProcessSpec::EvalMeasurement(baseline))
        })
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;
        let mut child = launch
            .spawn_until(Some(ledger.clone()), cancel, deadline)
            .await?;
        let output = child.output_until(cancel, deadline, MAX_OUTPUT).await?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "isolated replay measurement exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let result = self.binding.baseline.decode(&output.stdout)?;
        Ok(self.measured(result.final_tree, result.diff, result.origin_refs))
    }
}
