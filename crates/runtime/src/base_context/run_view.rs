//! The context a run actually holds, read from its last persisted checkpoint.

use crate::restore::{RestoredState, RunRestoreDescriptor};
use crate::{AgentRuntime, CorruptContextError, RunId, RunRestoreFailure, RuntimeError};

/// Messages and request settings recorded at a run's last snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct RunContextView {
    pub run_id: RunId,
    pub role_name: String,
    pub category: Option<String>,
    /// `Checkpoint` for live runs, otherwise the terminal phase.
    pub checkpoint_phase: String,
    pub updated_at_ns: i64,
    /// Absent for snapshots written before the inspector existed.
    pub selected_model: Option<String>,
    pub tool_names: Vec<String>,
    /// Secret-redacted history, ending at the last complete tool round.
    pub messages: Vec<providers::Message>,
    pub compaction_checkpoint_count: usize,
}

/// Where the window of a run in [`RunContextWindow`] comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunWindowSource {
    /// The window of the last request of the execution that is running now.
    Observed,
    Override,
    Catalog,
    Default,
}

impl From<event_bus::WindowSource> for RunWindowSource {
    fn from(source: event_bus::WindowSource) -> Self {
        match source {
            event_bus::WindowSource::Override => Self::Override,
            event_bus::WindowSource::Catalog => Self::Catalog,
            event_bus::WindowSource::Default => Self::Default,
        }
    }
}

/// What can be said of a run's window and of when compaction would start, read-only.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunContextWindow {
    /// The window in tokens and where it comes from; `None` when it cannot be stated without a
    /// lookup that was not made yet.
    pub window: Option<(u64, RunWindowSource)>,
    /// Whether the settings now in force compact automatically.
    pub compaction_enabled: bool,
    /// The share of the window at which compaction starts, in `(0, 1]`.
    pub threshold: f64,
}

impl AgentRuntime {
    /// The context window and the compaction policy of a run, stated without starting
    /// anything: no run is created, no model is called, and no catalog, provider or credential
    /// is touched. A live run's own last request gives its window; any other is resolved from
    /// the settings now in force, and only from lookups that were already made, so a window the
    /// core would have to fetch is reported as unknown. `selected_model` is the run's model as
    /// its checkpoint recorded it.
    pub fn run_context_window(
        &self,
        run_id: RunId,
        selected_model: Option<&str>,
    ) -> RunContextWindow {
        let (settings, resolved) = self
            .shared
            .model_settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .compaction_snapshot();
        let observed = self
            .run_context_usage(run_id)
            .map(|usage| usage.window_tokens)
            .filter(|window| *window > 0)
            .map(|window| (window, RunWindowSource::Observed));
        let window = observed.or_else(|| {
            let model = selected_model?;
            if let Some(window) = settings.model_overrides.get(model) {
                return Some((*window, RunWindowSource::Override));
            }
            // Without the catalog the settings have not met the models' own limits, so a
            // window found now would be the default rather than the model's.
            resolved.then(|| {
                let (window, source) = crate::compaction::policy::resolve_window(
                    &settings,
                    model,
                    self.shared.model.catalog_context_window(model),
                );
                (window, source.into())
            })
        });
        RunContextWindow {
            window,
            compaction_enabled: settings.enabled,
            threshold: settings.threshold,
        }
    }

    /// Read the last persisted context of a run without restoring or executing anything.
    ///
    /// A missing store or snapshot returns `None`; malformed persisted context returns an error.
    ///
    /// # Errors
    /// Returns [`RuntimeError::RunRestoreFailed`] when the stored context cannot be parsed.
    pub fn run_context_view(&self, run_id: RunId) -> Result<Option<RunContextView>, RuntimeError> {
        let fail = |cause: CorruptContextError| RuntimeError::RunRestoreFailed {
            run_id: run_id.to_string(),
            reason: RunRestoreFailure::CorruptContext(cause),
        };
        let Some(store) = self.shared.run_store.get() else {
            return Ok(None);
        };
        let Some(mut record) = store
            .restore_record(run_id)
            .map_err(|error| fail(CorruptContextError::snapshot_bundle_read(error)))?
        else {
            return Ok(None);
        };
        let mut descriptor: RunRestoreDescriptor = serde_json::from_str(&record.config_json)
            .map_err(|error| RuntimeError::RunRestoreFailed {
                run_id: run_id.to_string(),
                reason: RunRestoreFailure::from_descriptor_decode(error),
            })?;
        let view_descriptor = RunRestoreDescriptor {
            interrupted_tool_calls: Vec::new(),
            ..descriptor.clone()
        };
        // Interrupted calls block execution, not reading the history.
        record.config_json = serde_json::to_string(&view_descriptor)
            .map_err(|error| fail(CorruptContextError::descriptor_encode(error)))?;
        let history = RestoredState::from_record(&record)?;
        Ok(Some(RunContextView {
            run_id,
            role_name: std::mem::take(&mut descriptor.role),
            category: descriptor.category.take(),
            checkpoint_phase: record.terminal_phase,
            updated_at_ns: record.updated_at_ns,
            selected_model: descriptor.selected_model.take(),
            tool_names: std::mem::take(&mut descriptor.tool_names),
            messages: history.messages,
            compaction_checkpoint_count: history.checkpoints.len(),
        }))
    }
}
