//! The reasoning controls of the plain Anthropic API (`x-api-key`) transport.
//!
//! They are decided from what the Models API says the model supports (see [`super::capabilities`])
//! and from the run's pin (see [`crate::reasoning_pin`]); nothing here reads the Claude Agent
//! SDK's interim model table. An explicit effort is sent exactly as asked or refused before
//! anything is sent, with a reason the user can act on. No explicit effort sends no controls.

use serde_json::json;

use super::ClaudeReasoningControls;
use super::capabilities::ModelCapabilities;
use crate::reasoning_pin::{BLOCKED_WHY, PinKey, PinState, ReasoningPin};

pub(crate) const DEFAULT_TEMPERATURE_ONLY: &str =
    "Claude thinking and this model require the default temperature";

/// What one request is decided from.
pub(crate) struct ApiKeyInput<'a> {
    pub profile: &'a str,
    pub model: &'a str,
    pub max_tokens: u64,
    pub effort: Option<&'a str>,
    pub temperature: Option<f64>,
    /// The model's capabilities, or why there are none (see `capabilities::fetch_failure`). Only
    /// read for an explicit effort and for a temperature.
    pub capabilities: Result<ModelCapabilities, String>,
    /// The run's pin. `Absent` for a request that is not the run's own (it is never pinned).
    pub pin: &'a PinState,
}

/// What to send and what to record once it is sent.
#[derive(Debug, PartialEq)]
pub(crate) struct ApiKeyResolution {
    pub controls: ClaudeReasoningControls,
    /// Only the default temperature is valid: a temperature on the request is dropped.
    pub default_temperature: bool,
    pub pin: Option<ReasoningPin>,
}

/// A refusal, with the key to block when the saved record that caused it must stay refused.
#[derive(Debug, PartialEq)]
pub(crate) struct ApiKeyRefusal {
    pub text: String,
    pub block: Option<PinKey>,
}

const CONTINUE: &str = " root - on the thread, then continue; delegated - role/category, reload, message it; final reviewer - Worker's review_models, reload, re-delegate, same review_of (no verdict: not a failed round); own-model child - re-delegate with a supported effort.";

fn how_to_continue() -> String {
    format!(" To continue, change/remove the effort:{CONTINUE}")
}

fn how_to_continue_with_room(above: u64) -> String {
    format!(" To continue, raise max_tokens above {above} or change/remove the effort:{CONTINUE}")
}

/// `text` cut to `limit` characters, the last of them `…` when something was cut.
pub(crate) fn short(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    text.chars().take(limit - 1).chain(['…']).collect()
}

/// `none` and the efforts joined by `|`; an empty set is `[]`.
pub(crate) fn level_list(levels: &[&str]) -> String {
    if levels.is_empty() {
        "[]".to_owned()
    } else {
        levels.join("|")
    }
}

fn supported(capabilities: &Result<ModelCapabilities, String>) -> String {
    capabilities.as_ref().map_or_else(
        |_| "unknown".to_owned(),
        |known| level_list(&known.levels()),
    )
}

fn refuse(text: String, block: Option<PinKey>) -> ApiKeyRefusal {
    ApiKeyRefusal { text, block }
}

fn unsupported(input: &ApiKeyInput<'_>, effort: &str, caps: &ModelCapabilities) -> ApiKeyRefusal {
    refuse(
        format!(
            "effort \"{}\" is not supported by {} (Models API supports: {}).{}",
            short(effort, 12),
            short(input.model, 28),
            level_list(&caps.levels()),
            how_to_continue()
        ),
        None,
    )
}

fn no_data(input: &ApiKeyInput<'_>, effort: &str, source: &str) -> ApiKeyRefusal {
    refuse(
        format!(
            "effort \"{}\" not sent: no capability data for {} ({}; levels unknown).{}",
            short(effort, 12),
            short(input.model, 28),
            short(source, 40),
            how_to_continue()
        ),
        None,
    )
}

fn unreadable(
    input: &ApiKeyInput<'_>,
    effort: &str,
    why: &str,
    block: Option<PinKey>,
) -> ApiKeyRefusal {
    refuse(
        format!(
            "effort \"{}\" not sent: saved run settings unreadable ({}); supported: {}.{}",
            short(effort, 12),
            short(why, 40),
            supported(&input.capabilities),
            how_to_continue()
        ),
        block,
    )
}

fn thinking_shape(pin: &ReasoningPin) -> String {
    match pin
        .thinking
        .as_ref()
        .map(|thinking| thinking["type"].as_str())
    {
        Some(Some("adaptive")) => "adaptive".to_owned(),
        Some(Some("enabled")) => format!("enabled budget {}", pin_budget(pin).unwrap_or(0)),
        Some(Some("disabled")) => "disabled".to_owned(),
        _ => "effort only".to_owned(),
    }
}

fn pin_budget(pin: &ReasoningPin) -> Option<u64> {
    pin.thinking.as_ref()?["budget_tokens"].as_u64()
}

/// What the request carries: the pinned controls when the key is the pin's and they are still
/// supported, otherwise a fresh derivation.
pub(crate) fn resolve_api_key(input: &ApiKeyInput<'_>) -> Result<ApiKeyResolution, ApiKeyRefusal> {
    let key = PinKey {
        profile: input.profile.to_owned(),
        model: input.model.to_owned(),
        effort: input.effort.map(str::to_owned),
    };
    let explicit = input.effort;
    let resolution = match (input.pin, explicit) {
        (PinState::Pinned(pin), _) if pin.key() == key => reuse(input, pin)?,
        (PinState::Blocked(blocked), Some(effort)) if blocked == &key => {
            return Err(unreadable(input, effort, BLOCKED_WHY, None));
        }
        (PinState::Unreadable { why, .. }, Some(effort)) => {
            return Err(unreadable(input, effort, why, Some(key)));
        }
        _ => derive(input, key)?,
    };
    if resolution.default_temperature && input.temperature.is_some_and(|value| value != 1.0) {
        return Err(refuse(DEFAULT_TEMPERATURE_ONLY.to_owned(), None));
    }
    Ok(resolution)
}

fn reuse(input: &ApiKeyInput<'_>, pin: &ReasoningPin) -> Result<ApiKeyResolution, ApiKeyRefusal> {
    if let Some(effort) = pin.effort.as_deref() {
        let caps = input
            .capabilities
            .as_ref()
            .map_err(|source| no_data(input, effort, source))?;
        let thinking = pin
            .thinking
            .as_ref()
            .and_then(|thinking| thinking["type"].as_str());
        let still_supported = caps.supports(effort)
            && match thinking {
                Some("adaptive") => caps.adaptive,
                Some("enabled") => caps.enabled,
                _ => true,
            };
        if !still_supported {
            let others: Vec<_> = caps
                .levels()
                .into_iter()
                .filter(|level| *level != effort)
                .collect();
            return Err(refuse(
                format!(
                    "effort \"{}\" pinned as {} is no longer supported by {} (others: {}).{}",
                    short(effort, 12),
                    thinking_shape(pin),
                    short(input.model, 28),
                    level_list(&others),
                    how_to_continue()
                ),
                None,
            ));
        }
        if let Some(budget) = pin_budget(pin).filter(|budget| *budget >= input.max_tokens) {
            return Err(refuse(
                format!(
                    "effort \"{}\" pinned with budget {budget} does not fit max_tokens {} on {}.{}",
                    short(effort, 12),
                    input.max_tokens,
                    short(input.model, 28),
                    how_to_continue_with_room(budget)
                ),
                None,
            ));
        }
    }
    Ok(ApiKeyResolution {
        controls: ClaudeReasoningControls {
            thinking: pin.thinking.clone(),
            output_config: pin.output_config.clone(),
            context_management: None,
        },
        default_temperature: pin.default_temperature,
        pin: Some(pin.clone()),
    })
}

fn derive(input: &ApiKeyInput<'_>, key: PinKey) -> Result<ApiKeyResolution, ApiKeyRefusal> {
    let pin = |thinking, output_config, default_temperature| ReasoningPin {
        profile: key.profile.clone(),
        model: key.model.clone(),
        effort: key.effort.clone(),
        thinking,
        output_config,
        default_temperature,
    };
    let Some(effort) = input.effort else {
        // Nothing is sent for an effort that was not asked for; only a model that always thinks
        // restricts the temperature, and without data about the model the request goes as given.
        return Ok(match &input.capabilities {
            Ok(caps) => resolution(pin(None, None, caps.always_thinks())),
            Err(_) => ApiKeyResolution {
                controls: ClaudeReasoningControls::default(),
                default_temperature: false,
                pin: None,
            },
        });
    };
    let caps = input
        .capabilities
        .as_ref()
        .map_err(|source| no_data(input, effort, source))?;
    if effort == "none" {
        if !caps.disabled {
            return Err(unsupported(input, effort, caps));
        }
        return Ok(resolution(pin(
            Some(json!({"type": "disabled"})),
            None,
            false,
        )));
    }
    if !caps.supports(effort) {
        return Err(unsupported(input, effort, caps));
    }
    let output_config = Some(json!({"effort": effort}));
    if caps.adaptive {
        let thinking = json!({"type": "adaptive", "display": "summarized"});
        return Ok(resolution(pin(Some(thinking), output_config, true)));
    }
    if caps.enabled {
        let budget = match effort {
            "low" => 1024,
            "medium" => 4096,
            "high" => 16384,
            _ => return Err(unsupported(input, effort, caps)),
        };
        if input.max_tokens <= 1024 {
            return Err(refuse(
                format!(
                    "effort \"{}\" needs max_tokens above 1024 on {} (now {}).{}",
                    short(effort, 12),
                    short(input.model, 28),
                    input.max_tokens,
                    how_to_continue_with_room(1024)
                ),
                None,
            ));
        }
        let thinking =
            json!({"type": "enabled", "budget_tokens": u64::min(budget, input.max_tokens - 1)});
        return Ok(resolution(pin(Some(thinking), output_config, true)));
    }
    Ok(resolution(pin(None, output_config, caps.always_thinks())))
}

fn resolution(pin: ReasoningPin) -> ApiKeyResolution {
    ApiKeyResolution {
        controls: ClaudeReasoningControls {
            thinking: pin.thinking.clone(),
            output_config: pin.output_config.clone(),
            context_management: None,
        },
        default_temperature: pin.default_temperature,
        pin: Some(pin),
    }
}

#[cfg(test)]
#[path = "api_key_tests.rs"]
mod tests;
