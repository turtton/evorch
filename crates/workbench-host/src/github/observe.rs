//! Observing `[github]`: one read of the main file committed to storage, so that generations
//! and revisions follow what the owner wrote. Only an observation records a binding or its
//! removal; a file that cannot be read changes nothing.

#![cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

use config::{GithubBinding, GithubRead, GithubSettings, GithubUnobservable};
use event_bus::{DiagnosticEvent, DiagnosticSeverity, Event};
use sha2::{Digest, Sha256};
use storage::StorageError;
use storage::github_binding::{
    GithubBindingIdentity, GithubBindingRow, GithubObserveOutcome, ObservedBinding, ObservedGithub,
};
use storage::github_notice::GithubRowDiagnostic;

use super::designation;
use super::host::GithubHost;

/// What one committed observation saw.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct GithubObservation {
    pub(crate) settings: GithubSettings,
    /// Every stored binding after the commit, removed ones included.
    pub(crate) rows: Vec<GithubBindingRow>,
}

/// An observation and what its commit had to repair.
type Committed = (
    GithubObservation,
    Vec<Option<String>>,
    Vec<GithubRowDiagnostic>,
);

/// Why nothing was observed: nothing was committed either.
#[derive(Debug)]
pub(crate) enum ObserveError {
    Unobservable(GithubUnobservable),
    Storage(StorageError),
    /// The issued counters do not decode, so no value can be issued.
    StateUnreadable,
}

/// The project root as written: the form a stored identity is kept and compared in.
pub(super) fn written(project_root: &Path) -> String {
    project_root.to_string_lossy().into_owned()
}

impl GithubHost {
    /// Reads the main file and commits what it says about the bindings. Observations commit
    /// in the order of their reads: one lock covers both.
    pub(crate) fn observe(&self) -> Result<GithubObservation, ObserveError> {
        let outcome = self.read_and_commit();
        // Published only here, after the lock is released: publishing takes a runtime gate.
        match &outcome {
            Ok((_, quarantined, diagnostics)) => {
                for diagnostic in diagnostics {
                    self.report(diagnostic.code, &diagnostic.detail());
                }
                for key in quarantined {
                    self.report(
                        "github_binding_row_quarantined",
                        key.as_deref().unwrap_or("unreadable"),
                    );
                }
            }
            Err(ObserveError::StateUnreadable) => {
                if !self.state_reported.swap(true, Ordering::SeqCst) {
                    self.report("github_intake_state_unreadable", "counters");
                }
            }
            Err(ObserveError::Unobservable(_) | ObserveError::Storage(_)) => {}
        }
        outcome.map(|(observation, ..)| observation)
    }

    /// [`Self::observe`] for a caller that only has to make it happen.
    pub(super) fn observe_and_report(&self) {
        const FAILED: &str = "the GitHub intake settings could not be observed";
        match self.observe() {
            Ok(_) => {}
            Err(ObserveError::Unobservable(kind)) => tracing::warn!(?kind, "{FAILED}"),
            Err(ObserveError::Storage(error)) => tracing::warn!(%error, "{FAILED}"),
            Err(ObserveError::StateUnreadable) => tracing::warn!("{FAILED}: unreadable counters"),
        }
    }

    fn read_and_commit(&self) -> Result<Committed, ObserveError> {
        #[cfg(test)]
        self.hooks.before_lock();
        let _observing = self
            .observe_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let read = config::read_github(&self.parts.dir);
        designation::remember(&self.parts.dir, &read);
        let settings = match read {
            GithubRead::Observed(settings) => settings,
            GithubRead::Unobservable(kind) => return Err(ObserveError::Unobservable(kind)),
        };
        let observed = observed_of(&settings);
        #[cfg(test)]
        self.hooks.after_read();
        match self
            .storage
            .github_observe_commit(observed)
            .map_err(ObserveError::Storage)?
        {
            GithubObserveOutcome::Committed {
                rows,
                quarantined,
                changed: _,
                diagnostics,
            } => Ok((
                GithubObservation { settings, rows },
                quarantined,
                diagnostics,
            )),
            GithubObserveOutcome::StateUnreadable => Err(ObserveError::StateUnreadable),
        }
    }

    pub(super) fn report(&self, code: &str, detail: &str) {
        let Some(runtime) = self.parts.runtime.upgrade() else {
            return;
        };
        runtime.event_bus().emit(Event::new(DiagnosticEvent {
            source: "github_intake".into(),
            severity: DiagnosticSeverity::Warning,
            code: code.into(),
            detail: detail.into(),
            run_id: None,
            thread_id: None,
            call_id: None,
        }));
    }
}

fn observed_of(settings: &GithubSettings) -> ObservedGithub {
    let usable = settings
        .bindings
        .iter()
        .map(|(name, binding)| ObservedBinding {
            binding_key: name.clone(),
            identity: Some(GithubBindingIdentity {
                project_root: written(&binding.project_root),
                intake_thread: binding.intake_thread.clone(),
            }),
            config_fp: fingerprint(binding),
            repos: Some(binding.repos.clone()),
            lead: binding
                .conversation_thread
                .clone()
                .filter(|lead| binding.intake_thread.as_ref() != Some(lead)),
        });
    let closed = settings.closed.keys().map(|name| ObservedBinding {
        binding_key: name.clone(),
        identity: None,
        config_fp: "closed".into(),
        repos: None,
        lead: None,
    });
    ObservedGithub {
        enumerable: settings.bindings_enumerable,
        // An empty name cannot be stored, and must not fail the observation of the others.
        bindings: usable
            .chain(closed)
            .filter(|seen| !seen.binding_key.is_empty())
            .collect(),
    }
}

/// The digest of a binding in its normalized form: lists are compared without case, order or
/// repetition.
fn fingerprint(binding: &GithubBinding) -> String {
    let set = |items: &[String]| -> BTreeSet<String> {
        items.iter().map(|item| item.to_ascii_lowercase()).collect()
    };
    let normalized = serde_json::json!({
        "enabled": binding.enabled,
        "project_root": written(&binding.project_root),
        "intake_thread": binding.intake_thread,
        "conversation_thread": binding.conversation_thread,
        "poll_interval_minutes": binding.poll_interval_minutes,
        "intake_wakes_per_hour": binding.intake_wakes_per_hour,
        "repos": set(&binding.repos),
        "ignore": set(&binding.ignore),
        "blocked": set(&binding.blocked),
    });
    format!("{:x}", Sha256::digest(normalized.to_string().as_bytes()))
}
