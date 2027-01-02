//! What an evaluation candidate carries beyond the configuration file
//! (ADR 0036). Only the evaluation attaches it, to the candidate side's
//! [`crate::Config`]; loading a configuration never does.

use crate::prompt_overrides::PromptOverrides;

/// The evaluation-only part of a candidate.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EvalCandidate {
    pub prompts: PromptOverrides,
}
