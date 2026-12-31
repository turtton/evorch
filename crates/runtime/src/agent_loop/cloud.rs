//! The cloud side of one run's loop (ADR 0056 §10): where its environment tools run, and
//! the ids it keeps for its calls. For a local run everything here is one flag test.

use std::sync::Arc;

use serde_json::Value;

use super::LoopState;
use crate::checkpoint::SnapshotReference;
use crate::cloud_exec::{CLOUD_REUSED_TOOL_ID, CloudInterruptionLedger, CloudInterruptions};

impl LoopState {
    /// Takes over the saved ledger of this run. A run that only inherits the history does
    /// not get it.
    pub(super) fn load_cloud_ledger(&mut self, ledger: Option<CloudInterruptionLedger>) {
        self.cloud_interruptions = ledger
            .filter(|ledger| {
                ledger.run_id == self.task.run_id.to_string() && !ledger.calls.is_empty()
            })
            .map(|ledger| Arc::new(CloudInterruptions::restore(&ledger)));
    }

    /// Decides, once per execution, where the run's environment tools run. `Err` means the
    /// run has ended: it never falls back to this machine.
    pub(super) async fn prepare_cloud_route(
        &mut self,
    ) -> Result<Option<Arc<dyn tools::RemoteRoute>>, ()> {
        #[cfg(unix)]
        {
            use remote_exec::session::Resolution;

            let ran_in_cloud = self.cloud_interruptions.is_some();
            let Some(runtime) = self.runtime() else {
                return Ok(None);
            };
            let execution = runtime.shared.cloud_execution.get();
            let run_id = self.task.run_id.to_string();
            let resolved = match (execution, self.thread_id.as_deref()) {
                (None, _) => Ok(None),
                (Some(execution), Some(thread)) => match execution.resolve(&run_id, thread).await {
                    Ok(Resolution::Local) => Ok(None),
                    Ok(Resolution::Cloud(target)) => Ok(Some((execution, target))),
                    Err(error) => Err(error.to_string()),
                },
                (Some(_), None) if self.task.config.lane_scope.is_some() => Err(
                    "cannot determine the lane's thread; the cloud binding cannot be checked; \
                     not running locally"
                        .to_owned(),
                ),
                (Some(_), None) => Ok(None),
            };
            if ran_in_cloud && !matches!(resolved, Ok(Some(_))) {
                self.finish_error(crate::cloud_exec::RAN_IN_CLOUD.to_owned());
                return Err(());
            }
            match resolved {
                Ok(None) => Ok(None),
                Ok(Some((execution, target))) => {
                    let interruptions =
                        Arc::clone(self.cloud_interruptions.get_or_insert_default());
                    let storage = runtime
                        .shared
                        .run_store
                        .get()
                        .map(|store| store.handle.clone());
                    self.cloud_routed = true;
                    Ok(Some(Arc::new(execution.route(
                        run_id,
                        target,
                        storage,
                        interruptions,
                        self.policy.scratch_confined,
                        Arc::clone(&self.run_js_unconfirmed),
                    ))))
                }
                Err(error) => {
                    self.finish_error(error);
                    Err(())
                }
            }
        }
        #[cfg(not(unix))]
        {
            if self.cloud_interruptions.is_some() {
                self.finish_error(crate::cloud_exec::RAN_IN_CLOUD.to_owned());
                return Err(());
            }
            Ok(None)
        }
    }

    /// Whether this call of the run executes in its environment.
    pub(super) fn runs_in_environment(&self, tool: &str) -> bool {
        self.cloud_routed && crate::cloud_exec::is_environment_tool(tool)
    }

    /// Whether this call of the run stays on this machine but its own calls execute in its
    /// environment.
    pub(super) fn makes_environment_calls(&self, tool: &str) -> bool {
        self.cloud_routed && tool == tools::tools::run_js::NAME
    }

    /// The ids of every call in a response, before any of them is set aside. Empty unless
    /// the run is a cloud run.
    pub(super) fn cloud_response_ids(&self, calls: &[(String, String, Value)]) -> Vec<String> {
        if !self.cloud_routed {
            return Vec::new();
        }
        calls.iter().map(|(id, ..)| id.clone()).collect()
    }

    /// Why a cloud run cannot accept a response with these call ids.
    pub(super) fn cloud_refusal(&self, response: &[String]) -> Option<String> {
        if response.is_empty() {
            return None;
        }
        let ledger = self.cloud_interruptions.as_ref()?;
        let used = crate::sdk_rejection::used_ids(&self.context.messages);
        let id = ledger.first_reused(response, &used)?;
        Some(format!("{CLOUD_REUSED_TOOL_ID} (call ID: {id})"))
    }

    /// For a response that is now part of the history.
    pub(super) fn issue_cloud_ids(&self, response: &[String]) {
        if let Some(ledger) = &self.cloud_interruptions
            && !response.is_empty()
        {
            ledger.issue(response);
        }
    }

    /// Lets the environment calls of this batch be sent, if their ids are saved.
    pub(super) fn arm_cloud_calls(
        &self,
        saved: &SnapshotReference,
        calls: &[(String, String, Value)],
    ) {
        if let Some(ledger) = &self.cloud_interruptions
            && matches!(saved, SnapshotReference::RunContext { .. })
        {
            ledger.arm(
                calls
                    .iter()
                    .filter(|(_, name, _)| self.runs_in_environment(name))
                    .map(|(id, ..)| id.as_str()),
            );
            ledger.arm_parents(
                calls
                    .iter()
                    .filter(|(_, name, _)| self.makes_environment_calls(name))
                    .map(|(id, ..)| id.as_str()),
            );
        }
    }

    pub(super) fn expire_cloud_calls(&self) {
        if let Some(ledger) = &self.cloud_interruptions {
            ledger.expire_sendable();
        }
    }
}

impl LoopState {
    /// The call ids of the run's cloud ledger, if it has one.
    pub(crate) fn cloud_call_ids(&self) -> Option<std::collections::HashSet<String>> {
        self.cloud_interruptions
            .as_ref()
            .map(|ledger| ledger.call_ids())
    }
}
