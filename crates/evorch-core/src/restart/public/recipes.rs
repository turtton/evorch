//! Shared recovery evidence for both clean stop and planned restart.
use runtime::{RunId, quiesce::RecoveryRecipe};
use std::collections::BTreeMap;
use workbench_host::admin::{AdminFailure, AdminIo};
use workbench_protocol::{
    errors::{ErrorCode, ErrorDetails, RetryAdvice, WorkbenchError},
    namespaces::lifecycle::restart::RestartRefusalReason,
};
pub type Recipes = BTreeMap<RunId, RecoveryRecipe>;
/// Recipes and the binding generation inspected by their source. No always-valid default.
pub struct ObservedRecipes {
    pub recipes: Recipes,
    pub bindings: workbench_host::lane::BindingObservation,
    pub ledgers: RecipeLedgers,
}
/// Relational identities, not last-update timestamps or mutable display data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipeThreadLedger {
    pub inspected_root: Option<RunId>,
    pub lane: Option<(String, String, u64, u64)>,
    pub thread: Option<RecipeThreadState>,
    pub archive: workbench_host::areas::workspace::SidebarThreadArchive,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecipeThreadState {
    pub root: Option<String>,
    pub project_id: Option<String>,
    pub project_root: Option<String>,
    pub superseded: bool,
}
pub type RecipeLedgers = BTreeMap<String, RecipeThreadLedger>;
pub type RecipeLedgerKeys = BTreeMap<String, Option<RunId>>;
#[derive(Debug)]
pub enum LedgerVerification {
    Current(Option<storage::ThreadLedgerObservation>),
    Changed(RecipeLedgers),
}
/// The integration supplies CURRENT recipes without changing CLI ownership policy.
/// Runtime preflight remains authoritative; this port cannot grant execution authority.
pub trait RecipeSource: Send + Sync + 'static {
    fn collect(&self) -> AdminIo<'_, ObservedRecipes>;
    /// Only a new inspection may repair a missing retained binding.
    fn collect_for_admission(&self) -> AdminIo<'_, ObservedRecipes> {
        self.collect()
    }
    fn collect_for_preparation<'a>(
        &'a self,
        _cause: &'a mut Option<crate::restart::PreparationCause>,
    ) -> AdminIo<'a, ObservedRecipes> {
        self.collect()
    }
    fn verify_ledgers(&self, expected: RecipeLedgers) -> AdminIo<'_, LedgerVerification>;

    /// Read current values, including the archive authority, for these
    /// threads. No stamp: callers use this to detect a refusal, not to admit.
    fn read_ledgers(&self, keys: RecipeLedgerKeys) -> AdminIo<'_, RecipeLedgers> {
        Box::pin(async move {
            if keys.is_empty() {
                Ok(RecipeLedgers::new())
            } else {
                Err(WorkbenchError::new(
                    ErrorCode::StorageUnavailable,
                    "restart ledger reader unavailable",
                    RetryAdvice::Never,
                ))
            }
        })
    }
}
pub(crate) fn ledger_changed() -> AdminFailure {
    WorkbenchError::new(
        ErrorCode::Conflict,
        "restart ledger observation changed; inspect again",
        RetryAdvice::AfterResync,
    )
    .with_details(ErrorDetails::RestartRefusal {
        reason: RestartRefusalReason::ObservationChanged,
    })
}
pub(crate) fn ledger_keys(expected: &RecipeLedgers) -> RecipeLedgerKeys {
    expected
        .iter()
        .map(|(thread, ledger)| (thread.clone(), ledger.inspected_root))
        .collect()
}
