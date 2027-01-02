//! Drives the runtime quiesce API and the product `HostRestartGate` in the
//! order `RestartCoordinator` uses them, without the coordinator. The
//! coordinator-only stages (learning and evaluation pre-pause, approvals,
//! preparation deadline, diagnostics) are left out.
use runtime::{
    AgentRuntime, RuntimeError,
    producer::{ProducerGate, ProducerPause},
    quiesce::{
        DispatchDrainFence, HostRestartGate, HostRestartPhase, RestartAttempt, ResumeReceipt,
        SealedRestart,
    },
};

pub struct HostQuiesce {
    runtime: AgentRuntime,
    gate: HostRestartGate,
    producers: Vec<ProducerGate>,
    pauses: Vec<ProducerPause>,
    pub attempt: RestartAttempt,
    generation: u64,
}

impl HostQuiesce {
    pub fn begin(
        runtime: &AgentRuntime,
        gate: &HostRestartGate,
        producers: Vec<ProducerGate>,
        generation: u64,
    ) -> Result<Self, RuntimeError> {
        gate.claim_restart_admission()
            .map_err(|_| RuntimeError::RestartBusy)?;
        let attempt = match runtime.begin_restart_quiesce() {
            Ok(attempt) => attempt,
            Err(error) => {
                gate.release_restart_admission();
                return Err(error);
            }
        };
        let pauses = producers.iter().map(ProducerGate::pause).collect();
        assert!(gate.transition(generation, HostRestartPhase::Preparing));
        Ok(Self {
            runtime: runtime.clone(),
            gate: gate.clone(),
            producers,
            pauses,
            attempt,
            generation,
        })
    }

    pub async fn sealing(&self) -> Result<(), RuntimeError> {
        for producer in &self.producers {
            producer.drained().await;
        }
        self.runtime
            .fence_dispatch_restart_attempt(&self.attempt)
            .await?;
        self.runtime.begin_restart_sealing(&self.attempt)?;
        assert!(
            self.gate
                .transition(self.generation, HostRestartPhase::Sealing)
        );
        Ok(())
    }

    /// The fence is taken again: accepted input may have invalidated an ACK.
    pub async fn drain_and_fence(&self) -> Result<DispatchDrainFence, RuntimeError> {
        self.gate.drained().await;
        self.runtime
            .fence_dispatch_restart_attempt(&self.attempt)
            .await
    }

    pub async fn seal_with(
        &self,
        fence: DispatchDrainFence,
    ) -> Result<SealedRestart, RuntimeError> {
        self.gate
            .sealed(&self.runtime, self.generation, fence)
            .await
    }

    pub async fn seal(&self) -> Result<SealedRestart, RuntimeError> {
        let fence = self.drain_and_fence().await?;
        self.seal_with(fence).await
    }

    pub fn cancel(self) -> Result<ResumeReceipt, RuntimeError> {
        assert!(
            self.gate
                .transition(self.generation, HostRestartPhase::Cancelling)
        );
        let receipt = self.runtime.cancel_restart_quiesce(&self.attempt)?;
        for (producer, pause) in self.producers.iter().zip(self.pauses) {
            assert!(producer.resume(pause));
        }
        assert!(
            self.gate
                .transition(self.generation, HostRestartPhase::Open)
        );
        Ok(receipt)
    }
}
