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
    /// `fast` is reachable, but this Custom (OpenAI-compatible) provider has not turned on
    /// `supports_fast`: Fast is not offered, and a saved Fast is kept and shown as not enabled.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fast_not_enabled: bool,
}

impl AttributeReach {
    pub const fn is_none(&self) -> bool {
        !self.fast && !self.catalog && !self.fast_not_enabled
    }
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: an adapter reach with and without `fast_not_enabled`
    // When: serialized and read back
    // Then: the default writes no key (an older peer's bytes are unchanged), and a set flag
    //       survives and counts as a reach
    #[test]
    fn fast_not_enabled_is_absent_on_the_wire_unless_set() {
        let default = AttributeReach::default();
        assert!(default.is_none());
        assert_eq!(serde_json::to_string(&default).unwrap(), "{}");

        let reach = AttributeReach {
            fast: true,
            fast_not_enabled: true,
            ..AttributeReach::default()
        };
        assert!(!reach.is_none());
        let json = serde_json::to_string(&reach).unwrap();
        assert!(json.contains("\"fast_not_enabled\":true"), "{json}");
        assert_eq!(
            serde_json::from_str::<AttributeReach>(&json).unwrap(),
            reach
        );
    }
}
