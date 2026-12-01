//! システムプロンプト組立 (issue #49)。
//!
//! PR#48 の area module 規約に従い、サブモジュールは非公開とし、公開 API は
//! このモジュールから re-export する。組立はすべて純粋関数で構成され、
//! 同一入力に対してバイト単位で同一の出力を返す (AC3)。

mod assembly;
mod catalog;
mod composition;
mod family;
mod intent_gate;
mod intent_gate_policy;
mod key_triggers;

pub use assembly::{
    PromptPartKind, SystemPromptInput, assemble_system_prompt, assemble_system_prompt_parts,
};
pub use catalog::{
    CatalogSection, SystemPromptCatalog, SystemPromptCatalogBuilder, SystemPromptCatalogError,
};
pub(crate) use composition::build_catalog_with_review_entries;
pub use composition::{CatalogBuildInput, PromptCompositionError, build_catalog};
pub use family::{ModelFamily, classify};
pub use intent_gate_policy::{
    CLASSIFICATION_AXES, ClassificationAxis, EXECUTION_SHAPES, ExecutionShape,
    MUTATION_NO_CARRYOVER_RULE, TASK_KINDS, TaskKind, render_orchestrator_gate_body,
    render_routing_gate_body,
};
pub use key_triggers::{
    AvailableAgent, AvailableSkill, TriggerSource, default_role_triggers, render_key_triggers,
    triggers_from_availability,
};
pub(crate) mod model_preset;
