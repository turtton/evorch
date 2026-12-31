//! The generation a GitHub intake is known by.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Which GitHub intake a conversation was started for. A running or saved intake
/// conversation is bound to it: another generation is another intake.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct GithubGeneration(u64);

impl GithubGeneration {
    /// A value read back from storage. Holding one proves nothing: only the value the host
    /// issues now is current.
    #[must_use]
    pub const fn from_u64(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Debug for GithubGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GithubGeneration({})", self.0)
    }
}

impl fmt::Display for GithubGeneration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}
