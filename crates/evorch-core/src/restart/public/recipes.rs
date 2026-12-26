//! The recipe types a clean stop seals and the public restart reads, on every platform that
//! seals (Linux and aarch64-darwin). The public restart adapter itself stays in `implementation`.
use runtime::{RunId, quiesce::RecoveryRecipe};
use std::collections::BTreeMap;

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
