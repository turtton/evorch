//! The speed and Daybreak of a model candidate or selection.
//!
//! Two closed enums, never a free string: a client cannot name a tier or access program
//! the core did not define. `Standard` and `Off` are the defaults, are never written on the
//! wire and ask for nothing from the provider.

use serde::{Deserialize, Serialize};

/// Processing speed. `Fast` and `Ultrafast` are Codex service tiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelSpeed {
    #[default]
    Standard,
    Fast,
    Ultrafast,
}

impl ModelSpeed {
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Standard)
    }
}

/// The Daybreak access program a Codex request names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaybreakAccess {
    #[default]
    Off,
    Blue,
    Red,
}

impl DaybreakAccess {
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Off)
    }
}
