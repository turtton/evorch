//! パネル UI に関する設定型を定義します。

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Panel UI settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct PanelConfig {
    /// Layout name.
    pub layout: String,
    /// Key bindings (map from action name to key).
    pub keybinds: BTreeMap<String, String>,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            layout: "default".to_string(),
            keybinds: BTreeMap::new(),
        }
    }
}
