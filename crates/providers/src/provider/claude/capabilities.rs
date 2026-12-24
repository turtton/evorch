//! What the Anthropic Models API says each model can do with `effort` and `thinking`.
//!
//! The API-key backend decides its reasoning controls from this data alone; a model the API does
//! not describe has no controls to send, so an explicit effort for it is refused before sending.

use std::collections::HashMap;

use serde_json::Value;

use crate::ProviderError;

/// Efforts the Models API describes, from the lowest. `none` is the `disabled` thinking type.
pub(crate) const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// The effort and thinking capabilities of one model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModelCapabilities {
    effort: [bool; 5],
    pub adaptive: bool,
    pub enabled: bool,
    pub disabled: bool,
}

impl ModelCapabilities {
    /// Whether `level` is an effort the model supports. `none` is supported when thinking can be
    /// disabled; an unknown level is not supported.
    pub fn supports(&self, level: &str) -> bool {
        if level == "none" {
            return self.disabled;
        }
        EFFORTS
            .iter()
            .position(|known| *known == level)
            .is_some_and(|index| self.effort[index])
    }

    /// The supported explicit efforts, `none` first.
    pub fn levels(&self) -> Vec<&'static str> {
        let mut levels = Vec::new();
        if self.disabled {
            levels.push("none");
        }
        levels.extend(
            EFFORTS
                .iter()
                .zip(self.effort)
                .filter_map(|(level, supported)| supported.then_some(*level)),
        );
        levels
    }

    /// Whether the model thinks on every request: thinking cannot be disabled but can be on.
    pub fn always_thinks(&self) -> bool {
        !self.disabled && (self.adaptive || self.enabled)
    }

    fn and(self, other: Self) -> Self {
        let mut effort = self.effort;
        for (mine, theirs) in effort.iter_mut().zip(other.effort) {
            *mine &= theirs;
        }
        Self {
            effort,
            adaptive: self.adaptive && other.adaptive,
            enabled: self.enabled && other.enabled,
            disabled: self.disabled && other.disabled,
        }
    }
}

/// What the response said of one model: its capabilities, or the first level it left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Described(ModelCapabilities),
    Missing(&'static str),
}

fn supported(value: &Value) -> bool {
    value["supported"].as_bool() == Some(true)
}

impl Entry {
    fn parse(model: &Value) -> Self {
        let capabilities = &model["capabilities"];
        if !capabilities.is_object() {
            return Self::Missing("listed without capabilities");
        }
        let (effort, thinking) = (&capabilities["effort"], &capabilities["thinking"]["types"]);
        if !effort.is_object() {
            return Self::Missing("listed without effort data");
        }
        if !thinking.is_object() {
            return Self::Missing("listed without thinking data");
        }
        let effort_on = effort["supported"].as_bool() != Some(false);
        Self::Described(ModelCapabilities {
            effort: EFFORTS.map(|level| effort_on && supported(&effort[level])),
            adaptive: supported(&thinking["adaptive"]),
            enabled: supported(&thinking["enabled"]),
            disabled: supported(&thinking["disabled"]),
        })
    }

    /// Two descriptions of one name agree on what both support; without data for either, none.
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Described(left), Self::Described(right)) => Self::Described(left.and(right)),
            (missing @ Self::Missing(_), _) | (_, missing @ Self::Missing(_)) => missing,
        }
    }
}

/// The capabilities of every model one `/v1/models` listing described, kept for the lifetime of
/// the composition. Never stored on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapabilityMap(HashMap<String, Entry>);

impl CapabilityMap {
    /// Notes the listed `model`, and the stable `alias` of its dated snapshot when it has one.
    /// A name described more than once keeps what all of its descriptions support.
    pub fn insert(&mut self, id: &str, alias: Option<&str>, model: &Value) {
        let entry = Entry::parse(model);
        for name in std::iter::once(id).chain(alias) {
            self.0
                .entry(name.to_owned())
                .and_modify(|known| *known = known.merge(entry))
                .or_insert(entry);
        }
    }

    /// The capabilities of `model`, or why there are none.
    pub fn lookup(&self, model: &str) -> Result<ModelCapabilities, String> {
        match self.0.get(model) {
            Some(Entry::Described(capabilities)) => Ok(*capabilities),
            Some(Entry::Missing(reason)) => Err((*reason).to_owned()),
            None => Err("/v1/models did not list it".to_owned()),
        }
    }
}

/// Why a listing could not be fetched, short enough to sit in a refusal.
pub(crate) fn fetch_failure(error: &ProviderError) -> String {
    match error {
        ProviderError::Http { status, .. } => format!("/v1/models: HTTP {status}"),
        ProviderError::Timeout => "/v1/models: timeout".to_owned(),
        ProviderError::RateLimited { .. } => "/v1/models: rate limited".to_owned(),
        ProviderError::Transport { .. } => "/v1/models: network error".to_owned(),
        ProviderError::InvalidJson { .. } | ProviderError::InvalidSse { .. } => {
            "/v1/models: invalid response".to_owned()
        }
        ProviderError::RetriesExhausted { last, .. } => fetch_failure(last),
        _ => "/v1/models: request failed".to_owned(),
    }
}

/// The Models API's own error with everything the upstream said removed: its body, URLs and
/// anything it echoed back. Only the kind of failure (and the HTTP status) remains.
pub(crate) fn models_api_error(error: ProviderError) -> ProviderError {
    const LABEL: &str = "Anthropic Models API (/v1/models)";
    match error {
        ProviderError::Http { status, .. } => ProviderError::Http {
            status,
            body: format!("{LABEL} request failed"),
        },
        ProviderError::Transport { .. } => ProviderError::Transport {
            message: format!("{LABEL} could not be reached"),
        },
        ProviderError::InvalidJson { .. } | ProviderError::InvalidSse { .. } => {
            ProviderError::InvalidJson {
                detail: format!("{LABEL} response is invalid"),
            }
        }
        ProviderError::Request(_) => {
            ProviderError::Request(format!("{LABEL} request could not be built"))
        }
        ProviderError::RetriesExhausted { attempts, last } => ProviderError::RetriesExhausted {
            attempts,
            last: Box::new(models_api_error(*last)),
        },
        other @ (ProviderError::RateLimited { .. } | ProviderError::Timeout) => other,
        // Errors that carry no upstream body of their own.
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn model(effort: &Value, thinking: &Value) -> Value {
        json!({"capabilities": {"effort": effort, "thinking": {"supported": true, "types": thinking}}})
    }

    fn full() -> Value {
        model(
            &json!({"supported": true, "low": {"supported": true}, "medium": {"supported": true},
                "high": {"supported": true}, "xhigh": {"supported": true}, "max": {"supported": true}}),
            &json!({"adaptive": {"supported": true}, "enabled": {"supported": false}, "disabled": {"supported": true}}),
        )
    }

    fn map(entries: &[(&str, Option<&str>, Value)]) -> CapabilityMap {
        let mut map = CapabilityMap::default();
        for (id, alias, value) in entries {
            map.insert(id, *alias, value);
        }
        map
    }

    // Given: a complete response, with `between_tools`-style extras and a level left out
    // When: it is read
    // Then: only the supported levels are reported; a missing key is not supported; extras are
    //       ignored
    #[test]
    fn a_missing_key_is_unsupported_and_extras_are_ignored() {
        let mut value = full();
        value["capabilities"]["effort"]
            .as_object_mut()
            .unwrap()
            .remove("xhigh");
        value["capabilities"]["thinking"]["types"]["between_tools"] = json!({"supported": true});
        let capabilities = map(&[("m", None, value)]).lookup("m").unwrap();
        assert_eq!(
            capabilities.levels(),
            ["none", "low", "medium", "high", "max"]
        );
        assert!(capabilities.adaptive && !capabilities.enabled);
        assert!(!capabilities.supports("xhigh") && !capabilities.supports("unknown"));
        assert!(capabilities.supports("none"));
    }

    // Given: each level of the hierarchy missing in turn, and a model that is not listed
    // When: it is looked up
    // Then: the reason names the first missing level
    #[test]
    fn each_missing_level_has_its_own_reason() {
        let described = map(&[
            ("bare", None, json!({"id": "bare"})),
            (
                "no-effort",
                None,
                json!({"capabilities": {"thinking": {"types": {}}}}),
            ),
            ("no-thinking", None, json!({"capabilities": {"effort": {}}})),
        ]);
        assert_eq!(
            described.lookup("bare"),
            Err("listed without capabilities".into())
        );
        assert_eq!(
            described.lookup("no-effort"),
            Err("listed without effort data".into())
        );
        assert_eq!(
            described.lookup("no-thinking"),
            Err("listed without thinking data".into())
        );
        assert_eq!(
            described.lookup("absent"),
            Err("/v1/models did not list it".into())
        );
    }

    // Given: an effort group that says it is unsupported as a whole
    // When: it is read
    // Then: no level is supported even when a level says it is
    #[test]
    fn an_unsupported_effort_group_supports_no_level() {
        let value = model(
            &json!({"supported": false, "high": {"supported": true}}),
            &json!({"adaptive": {"supported": true}}),
        );
        let capabilities = map(&[("m", None, value)]).lookup("m").unwrap();
        assert_eq!(capabilities.levels(), Vec::<&str>::new());
        assert!(!capabilities.disabled && capabilities.always_thinks());
    }

    // Given: a dated snapshot and a second one with the same alias, with different capabilities
    // When: the alias is looked up
    // Then: it supports only what both do; a snapshot without data makes the alias have none
    #[test]
    fn an_alias_supports_what_all_its_snapshots_do() {
        let mut narrower = full();
        narrower["capabilities"]["effort"]["max"] = json!({"supported": false});
        let capabilities = map(&[
            (
                "claude-sonnet-4-6-20260101",
                Some("claude-sonnet-4-6"),
                full(),
            ),
            (
                "claude-sonnet-4-6-20260201",
                Some("claude-sonnet-4-6"),
                narrower,
            ),
        ]);
        assert!(
            capabilities
                .lookup("claude-sonnet-4-6-20260101")
                .unwrap()
                .supports("max")
        );
        assert!(
            !capabilities
                .lookup("claude-sonnet-4-6")
                .unwrap()
                .supports("max")
        );
        let with_gap = map(&[
            ("claude-opus-4-6-20260101", Some("claude-opus-4-6"), full()),
            (
                "claude-opus-4-6-20260201",
                Some("claude-opus-4-6"),
                json!({"id": "x"}),
            ),
        ]);
        assert_eq!(
            with_gap.lookup("claude-opus-4-6"),
            Err("listed without capabilities".into())
        );
    }

    // Given: Models API failures whose bodies carry a key and a URL
    // When: they are normalised
    // Then: only the kind (and the HTTP status) survives, and the source text names the status
    #[test]
    fn the_models_api_error_keeps_only_its_kind() {
        let body = "key sk-secret https://private.example/v1/models";
        let normalised = [
            models_api_error(ProviderError::Http {
                status: 503,
                body: body.into(),
            }),
            models_api_error(ProviderError::Transport {
                message: body.into(),
            }),
            models_api_error(ProviderError::InvalidJson {
                detail: body.into(),
            }),
            models_api_error(ProviderError::InvalidSse {
                detail: body.into(),
            }),
            models_api_error(ProviderError::Request(body.into())),
            models_api_error(ProviderError::RetriesExhausted {
                attempts: 3,
                last: Box::new(ProviderError::Http {
                    status: 502,
                    body: body.into(),
                }),
            }),
        ];
        for error in &normalised {
            let text = error.to_string();
            assert!(
                !text.contains("sk-secret") && !text.contains("private.example"),
                "{text}"
            );
            assert!(text.contains("Anthropic Models API (/v1/models)"), "{text}");
        }
        assert_eq!(fetch_failure(&normalised[0]), "/v1/models: HTTP 503");
        assert_eq!(fetch_failure(&normalised[1]), "/v1/models: network error");
        assert_eq!(
            fetch_failure(&normalised[2]),
            "/v1/models: invalid response"
        );
        assert_eq!(fetch_failure(&normalised[5]), "/v1/models: HTTP 502");
        assert_eq!(
            models_api_error(ProviderError::Timeout),
            ProviderError::Timeout
        );
        assert_eq!(
            fetch_failure(&ProviderError::Timeout),
            "/v1/models: timeout"
        );
    }
}
