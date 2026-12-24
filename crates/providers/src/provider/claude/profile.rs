//! The wire form of Claude reasoning controls, and the interim model table of effort levels the
//! Claude Agent SDK still uses. The API-key backend does not read the table: it decides from the
//! Models API (see `capabilities.rs` and `api_key.rs`).

use serde::Serialize;
use serde_json::Value;

#[cfg(test)]
use crate::ProviderError;
#[cfg(test)]
use serde_json::json;

/// Updating this pinned profile is a release decision, never a mid-run mutation. Only the table
/// tests of the interim effort table use it: the API-key backend decides from the Models API.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClaudeWireProfile;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct ClaudeReasoningControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_management: Option<Value>,
}

#[cfg(test)]
impl ClaudeReasoningControls {
    pub fn is_enabled(&self) -> bool {
        self.thinking
            .as_ref()
            .and_then(|thinking| thinking["type"].as_str())
            .is_some_and(|kind| kind != "disabled")
    }
}

#[cfg(test)]
impl ClaudeWireProfile {
    /// `None` preserves an unspecified configuration; `Some("none")` disables thinking.
    /// Effort/budget changes are explicit cache boundaries and must stay stable per run.
    pub fn reasoning(
        &self,
        model: &str,
        max_tokens: u64,
        effort: Option<&str>,
    ) -> Result<ClaudeReasoningControls, ProviderError> {
        let Some(effort) = effort else {
            return Ok(ClaudeReasoningControls::default());
        };
        let mode = model_mode(model).ok_or_else(|| {
            ProviderError::Request(format!(
                "Claude OAuth reasoning controls are not supported for model {model}"
            ))
        })?;
        if !mode.effort_levels().contains(&effort) {
            if effort == "none" && mode.requires_thinking() {
                return Err(ProviderError::Request(format!(
                    "Claude model {model} requires thinking; select low effort instead"
                )));
            }
            return Err(ProviderError::Request(format!(
                "Claude OAuth reasoning effort {effort:?} is not supported for model {model}"
            )));
        }
        if effort == "none" {
            return Ok(ClaudeReasoningControls {
                thinking: Some(json!({"type": "disabled"})),
                ..Default::default()
            });
        }
        let budget = match effort {
            "low" => 1024,
            "medium" => 4096,
            "high" => 16384,
            _ => 0,
        };
        // Native Claude Code sends this when `showThinkingSummaries` is on; its default
        // `updates` display omits thinking text, leaving the transcript nothing to show.
        let thinking = if mode.is_adaptive() {
            json!({"type": "adaptive", "display": "summarized"})
        } else {
            if max_tokens <= 1024 {
                return Err(ProviderError::Request(
                    "Claude extended thinking requires max_tokens greater than 1024".into(),
                ));
            }
            json!({"type": "enabled", "budget_tokens": budget.min(max_tokens - 1)})
        };
        Ok(ClaudeReasoningControls {
            thinking: Some(thinking),
            output_config: (mode.is_adaptive() || mode == ModelMode::ManualEffort)
                .then(|| json!({"effort": effort})),
            context_management: (mode != ModelMode::ManualLegacy)
                .then(|| json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]})),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelMode {
    Adaptive,
    AdaptiveXhigh,
    AdaptiveRequired,
    AdaptiveRequiredXhigh,
    Manual,
    ManualEffort,
    ManualLegacy,
}

impl ModelMode {
    fn effort_levels(self) -> &'static [&'static str] {
        match self {
            Self::Manual | Self::ManualEffort | Self::ManualLegacy => {
                &["none", "low", "medium", "high"]
            }
            Self::Adaptive => &["none", "low", "medium", "high", "max"],
            Self::AdaptiveXhigh => &["none", "low", "medium", "high", "xhigh", "max"],
            Self::AdaptiveRequired => &["low", "medium", "high", "max"],
            Self::AdaptiveRequiredXhigh => &["low", "medium", "high", "xhigh", "max"],
        }
    }

    #[cfg(test)]
    fn is_adaptive(self) -> bool {
        matches!(
            self,
            Self::Adaptive
                | Self::AdaptiveXhigh
                | Self::AdaptiveRequired
                | Self::AdaptiveRequiredXhigh
        )
    }

    #[cfg(test)]
    fn requires_thinking(self) -> bool {
        matches!(self, Self::AdaptiveRequired | Self::AdaptiveRequiredXhigh)
    }
}

/// Explicit reasoning efforts accepted for this model.
/// Unknown model IDs have no supported explicit effort; an unspecified effort remains valid.
pub fn effort_levels(model: &str) -> &'static [&'static str] {
    model_mode(model).map_or(&[], ModelMode::effort_levels)
}

fn model_mode(model: &str) -> Option<ModelMode> {
    for (name, mode) in [
        ("claude-sonnet-4-6", ModelMode::Adaptive),
        ("claude-opus-4-6", ModelMode::Adaptive),
        ("claude-opus-4-7", ModelMode::AdaptiveXhigh),
        ("claude-opus-4-8", ModelMode::AdaptiveXhigh),
        ("claude-opus-5", ModelMode::AdaptiveXhigh),
        ("claude-sonnet-5", ModelMode::AdaptiveXhigh),
        ("claude-haiku-5-5", ModelMode::AdaptiveXhigh),
        ("claude-opus-5-5", ModelMode::AdaptiveRequiredXhigh),
        ("claude-sonnet-5-5", ModelMode::AdaptiveRequiredXhigh),
        ("claude-fable-5", ModelMode::AdaptiveRequiredXhigh),
        ("claude-fable-5-1", ModelMode::AdaptiveRequiredXhigh),
        ("claude-fable-5-2", ModelMode::AdaptiveRequiredXhigh),
        ("claude-mythos-5", ModelMode::AdaptiveRequiredXhigh),
        ("claude-mythos-5-1", ModelMode::AdaptiveRequiredXhigh),
        ("claude-mythos-5-2", ModelMode::AdaptiveRequiredXhigh),
        ("claude-mythos-preview", ModelMode::AdaptiveRequired),
        ("claude-opus-4-5", ModelMode::ManualEffort),
        ("claude-sonnet-4-5", ModelMode::Manual),
        ("claude-haiku-4-5", ModelMode::Manual),
        ("claude-opus-4-1", ModelMode::Manual),
        ("claude-opus-4-0", ModelMode::Manual),
        ("claude-sonnet-4-0", ModelMode::Manual),
        ("claude-opus-4", ModelMode::Manual),
        ("claude-sonnet-4", ModelMode::Manual),
        ("claude-3-7-sonnet", ModelMode::ManualLegacy),
    ] {
        if model == name
            || model.strip_prefix(name).is_some_and(|suffix| {
                suffix.strip_prefix('-').is_some_and(|date| {
                    date.len() == 8 && date.bytes().all(|digit| digit.is_ascii_digit())
                })
            })
        {
            return Some(mode);
        }
    }
    None
}

#[cfg(test)]
#[path = "profile_tests.rs"]
mod tests;
