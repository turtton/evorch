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

/// Which values a profile's adapter can carry at all, before any model list says more. It is
/// the core's one judgement of what an adapter sends (`ApiProtocolConfig::sends_service_tier`
/// and `sends_codex_attributes`); a client never infers it from a provider or model name.
/// Standard and off need no entry: every adapter carries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributeReach {
    /// The adapter sends a service tier, so `fast` can be sent.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fast: bool,
    /// The adapter is a Codex subscription's: `ultrafast` and Daybreak can be sent, and the
    /// model list decides, per model, which of `fast`, `ultrafast`, Blue and Red it offers.
    #[serde(default, skip_serializing_if = "is_false")]
    pub catalog: bool,
}

impl AttributeReach {
    pub const fn is_none(&self) -> bool {
        !self.fast && !self.catalog
    }
}

const fn is_false(value: &bool) -> bool {
    !*value
}
