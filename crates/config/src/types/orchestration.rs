//! オーケストレーションの境界設定型を定義します。

use std::num::NonZeroU32;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Boundary settings for orchestration.
///
/// Every limit must be a positive value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestrationConfig {
    /// Maximum number of independent review rounds for a thread goal. A goal that reaches the limit becomes Blocked.
    ///
    /// Applies to newly created goals; the limit of already created goals is unchanged.
    pub max_review_rounds: NonZeroU32,
}

impl Default for OrchestrationConfig {
    fn default() -> Self {
        Self {
            max_review_rounds: NonZeroU32::MIN.saturating_add(2),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OrchestrationConfig;

    // Given: 既定の OrchestrationConfig
    // When: 既定値を参照する
    // Then: レビューラウンドの上限が正の既定値である
    #[test]
    fn orchestration_defaults_are_bounded() {
        let config = OrchestrationConfig::default();

        assert_eq!(config.max_review_rounds.get(), 3);
    }
}
