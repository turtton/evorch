//! Whether Chat Completions reasoning is resent as `reasoning_content`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Whether a Chat Completions model's own reasoning is resent to the same model ID as
/// `reasoning_content` (representation in the config file and in run records).
///
/// Persisted in run records; never rename variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningReplay {
    /// Resend the reasoning.
    Preserve,
    /// Do not resend the reasoning.
    Omit,
}

impl ReasoningReplay {
    /// Every value accepted in the config file.
    pub const ALL: [Self; 2] = [Self::Preserve, Self::Omit];

    /// Serialized identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preserve => "preserve",
            Self::Omit => "omit",
        }
    }

    /// Parse a serialized identifier; unknown values are `None`.
    pub fn from_config_str(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.as_str() == value)
    }
}
