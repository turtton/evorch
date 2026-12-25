//! The reasoning settings a run was first sent with, kept for the run.
//!
//! The Claude API-key backend derives its reasoning controls from what the Models API says the
//! model supports. A run keeps the controls it first used, so a reload that changes what the
//! model is said to support never changes a request mid-run: the pinned controls are sent
//! unchanged or the request is refused. The pin is saved with the run as one record whose
//! shape this module owns; the runtime stores it as an opaque value and never reads it.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::provider::claude::EFFORTS;

/// What a pin is for: the model it was derived on and the effort the run asked for. A different
/// key is an explicit boundary (a new model or effort was chosen) and derives again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinKey {
    pub profile: String,
    pub model: String,
    pub effort: Option<String>,
}

/// The reasoning controls one run sends on a model and effort.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReasoningPin {
    pub profile: String,
    pub model: String,
    pub effort: Option<String>,
    pub thinking: Option<Value>,
    pub output_config: Option<Value>,
    /// Whether the run's requests carry the default temperature only.
    pub default_temperature: bool,
}

impl ReasoningPin {
    pub fn key(&self) -> PinKey {
        PinKey {
            profile: self.profile.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
        }
    }

    /// Whether `thinking` is an enabled budget a derivation gives `level`: only `low`, `medium`
    /// and `high` have one, and the budget is theirs (1024, 4096, 16384) cut to the room of a
    /// request, which always leaves at least 1024.
    fn is_derivable_budget(level: &str, thinking: &Value) -> bool {
        let cap = match level {
            "low" => 1024,
            "medium" => 4096,
            "high" => 16384,
            _ => return false,
        };
        thinking["type"] == "enabled"
            && thinking.as_object().is_some_and(|map| map.len() == 2)
            && thinking["budget_tokens"]
                .as_u64()
                .is_some_and(|budget| (1024..=cap).contains(&budget))
    }

    /// Whether the controls are what a derivation can produce for the effort.
    fn is_consistent(&self) -> bool {
        match self.effort.as_deref() {
            None => self.thinking.is_none() && self.output_config.is_none(),
            Some("none") => {
                self.thinking == Some(json!({"type": "disabled"}))
                    && self.output_config.is_none()
                    && !self.default_temperature
            }
            Some(level) => {
                EFFORTS.contains(&level)
                    && self.output_config == Some(json!({"effort": level}))
                    && match &self.thinking {
                        None => true,
                        Some(thinking) => {
                            self.default_temperature
                                && (thinking
                                    == &json!({"type": "adaptive", "display": "summarized"})
                                    || Self::is_derivable_budget(level, thinking))
                        }
                    }
            }
        }
    }
}

/// What the run's record says.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PinState {
    /// Nothing was recorded: the run was saved before pins existed, or has sent nothing yet.
    #[default]
    Absent,
    Pinned(ReasoningPin),
    /// An explicit effort that was refused because the saved record could not be read. The same
    /// key stays refused for the run, also after a restart.
    Blocked(PinKey),
    /// A record that cannot be read. It is kept as it was, to be written back unchanged.
    Unreadable {
        raw: Value,
        why: String,
    },
}

/// Why a blocked key is refused: what the record said when it was refused is not kept.
pub const BLOCKED_WHY: &str = "previously refused: settings unreadable";

/// The run's pin, shared by every request of the run and by its saving.
#[derive(Clone, Debug, Default)]
pub struct ReasoningPinCell(Arc<Mutex<PinState>>);

impl ReasoningPinCell {
    pub fn state(&self) -> PinState {
        self.lock().clone()
    }

    pub fn seed(&self, state: PinState) {
        *self.lock() = state;
    }

    pub fn set(&self, pin: ReasoningPin) {
        *self.lock() = PinState::Pinned(pin);
    }

    pub fn block(&self, key: PinKey) {
        *self.lock() = PinState::Blocked(key);
    }

    /// The record to save, or `None` when there is nothing to record.
    pub fn snapshot(&self) -> Option<SavedReasoningPin> {
        encode(&self.lock())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PinState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

const VERSION: u64 = 1;

/// The record as the descriptor stores it: opaque to everything but [`decode`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SavedReasoningPin(pub Value);

/// Deserializes a field that is present (also as `null`) into `Some`, so that only an absent
/// field is `None`. Use with `#[serde(default, deserialize_with = "...")]`.
pub fn deserialize_present<'de, D>(deserializer: D) -> Result<Option<SavedReasoningPin>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(|value| Some(SavedReasoningPin(value)))
}

fn encode(state: &PinState) -> Option<SavedReasoningPin> {
    let value = match state {
        PinState::Absent => return None,
        PinState::Pinned(pin) => json!({"v": VERSION, "pin": pin}),
        PinState::Blocked(key) => json!({"v": VERSION, "blocked": key}),
        PinState::Unreadable { raw, .. } => raw.clone(),
    };
    Some(SavedReasoningPin(value))
}

/// Reads a saved record. A record that cannot be read is [`PinState::Unreadable`] with a short
/// reason; it is never an error, so one bad record cannot stop any other from being restored.
pub fn decode(saved: &SavedReasoningPin) -> PinState {
    let unreadable = |why: String| PinState::Unreadable {
        raw: saved.0.clone(),
        why,
    };
    let Some(record) = saved.0.as_object() else {
        return unreadable(
            if saved.0.is_null() {
                "null"
            } else {
                "malformed"
            }
            .to_owned(),
        );
    };
    match record.get("v").map(Value::as_u64) {
        Some(Some(VERSION)) => {}
        Some(Some(other)) => return unreadable(format!("unknown version {other}")),
        _ => return unreadable("malformed".to_owned()),
    }
    match (record.len(), record.get("pin"), record.get("blocked")) {
        (2, Some(pin), None) => match serde_json::from_value::<ReasoningPin>(pin.clone()) {
            Ok(pin) if pin.is_consistent() => PinState::Pinned(pin),
            Ok(_) => unreadable("inconsistent".to_owned()),
            Err(_) => unreadable("malformed".to_owned()),
        },
        (2, None, Some(key)) => match serde_json::from_value::<PinKey>(key.clone()) {
            Ok(key) if key.effort.is_some() => PinState::Blocked(key),
            Ok(_) => unreadable("inconsistent".to_owned()),
            Err(_) => unreadable("malformed".to_owned()),
        },
        _ => unreadable("malformed".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pin(effort: Option<&str>, thinking: Option<Value>, output: Option<Value>) -> ReasoningPin {
        ReasoningPin {
            profile: "claude".into(),
            model: "claude-sonnet-4-6".into(),
            effort: effort.map(str::to_owned),
            thinking,
            output_config: output,
            default_temperature: true,
        }
    }

    fn adaptive_high() -> ReasoningPin {
        pin(
            Some("high"),
            Some(json!({"type": "adaptive", "display": "summarized"})),
            Some(json!({"effort": "high"})),
        )
    }

    // Given: each state the cell can hold
    // When: it is saved and read back
    // Then: pinned and blocked records round-trip; absent saves nothing
    #[test]
    fn pinned_and_blocked_records_round_trip() {
        let cell = ReasoningPinCell::default();
        assert_eq!(cell.snapshot(), None);
        cell.set(adaptive_high());
        let saved = cell.snapshot().unwrap();
        assert_eq!(decode(&saved), PinState::Pinned(adaptive_high()));
        let key = adaptive_high().key();
        cell.block(key.clone());
        assert_eq!(decode(&cell.snapshot().unwrap()), PinState::Blocked(key));
    }

    // Given: records that cannot be read
    // When: they are decoded
    // Then: each is unreadable with its reason, and saving it writes the same value back
    #[test]
    fn an_unreadable_record_is_written_back_unchanged() {
        let valid = serde_json::to_value(adaptive_high()).unwrap();
        let mut inconsistent = valid.clone();
        inconsistent["output_config"] = json!({"effort": "low"});
        let cases = [
            (Value::Null, "null"),
            (json!({"v": 99}), "unknown version 99"),
            (json!({"v": 1}), "malformed"),
            (json!("text"), "malformed"),
            (json!({"v": "1", "pin": valid}), "malformed"),
            (json!({"v": 1, "pin": valid, "blocked": valid}), "malformed"),
            (json!({"v": 1, "pin": {"profile": "p"}}), "malformed"),
            (json!({"v": 1, "pin": inconsistent}), "inconsistent"),
            (
                json!({"v": 1, "blocked": {"profile": "p", "model": "m", "effort": null}}),
                "inconsistent",
            ),
        ];
        for (raw, expected) in cases {
            let state = decode(&SavedReasoningPin(raw.clone()));
            assert_eq!(
                state,
                PinState::Unreadable {
                    raw: raw.clone(),
                    why: expected.to_owned()
                },
                "{raw}"
            );
            let cell = ReasoningPinCell::default();
            cell.seed(state);
            assert_eq!(cell.snapshot(), Some(SavedReasoningPin(raw)));
        }
    }

    // Given: the pin shapes a derivation produces
    // When: they are checked for consistency
    // Then: each is accepted, and a shape with a mismatched effort or budget is not
    #[test]
    fn only_derivable_shapes_are_consistent() {
        let enabled = |budget: Value| json!({"type": "enabled", "budget_tokens": budget});
        for good in [
            pin(None, None, None),
            ReasoningPin {
                default_temperature: false,
                ..pin(Some("none"), Some(json!({"type": "disabled"})), None)
            },
            pin(Some("max"), None, Some(json!({"effort": "max"}))),
            pin(
                Some("low"),
                Some(enabled(json!(1024))),
                Some(json!({"effort": "low"})),
            ),
            adaptive_high(),
        ] {
            assert!(good.is_consistent(), "{good:?}");
        }
        for bad in [
            pin(None, Some(json!({"type": "disabled"})), None),
            pin(Some("none"), None, None),
            pin(Some("turbo"), None, Some(json!({"effort": "turbo"}))),
            pin(
                Some("low"),
                Some(enabled(json!(0))),
                Some(json!({"effort": "low"})),
            ),
            pin(
                Some("low"),
                Some(enabled(json!("big"))),
                Some(json!({"effort": "low"})),
            ),
            pin(
                Some("low"),
                Some(json!({"type": "adaptive"})),
                Some(json!({"effort": "low"})),
            ),
            // A budget outside the level's range, and a level that has no budget.
            pin(
                Some("low"),
                Some(enabled(json!(16384))),
                Some(json!({"effort": "low"})),
            ),
            pin(
                Some("high"),
                Some(enabled(json!(1))),
                Some(json!({"effort": "high"})),
            ),
            pin(
                Some("xhigh"),
                Some(enabled(json!(4096))),
                Some(json!({"effort": "xhigh"})),
            ),
            pin(
                Some("max"),
                Some(enabled(json!(4096))),
                Some(json!({"effort": "max"})),
            ),
            // Thinking that is sent restricts the temperature; disabled thinking does not.
            ReasoningPin {
                default_temperature: false,
                ..adaptive_high()
            },
            pin(Some("none"), Some(json!({"type": "disabled"})), None),
        ] {
            assert!(!bad.is_consistent(), "{bad:?}");
        }
        for good in [
            pin(
                Some("high"),
                Some(enabled(json!(8191))),
                Some(json!({"effort": "high"})),
            ),
            ReasoningPin {
                default_temperature: false,
                ..pin(Some("none"), Some(json!({"type": "disabled"})), None)
            },
        ] {
            assert!(good.is_consistent(), "{good:?}");
        }
    }

    // Given: a descriptor-like struct using the presence rule
    // When: the field is absent, null or a record
    // Then: only an absent field is `None`; a null field is kept as a record that is unreadable
    #[test]
    fn only_an_absent_field_is_none() {
        #[derive(Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "deserialize_present")]
            pin: Option<SavedReasoningPin>,
        }
        let absent: Holder = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.pin, None);
        let null: Holder = serde_json::from_str(r#"{"pin": null}"#).unwrap();
        assert_eq!(null.pin, Some(SavedReasoningPin(Value::Null)));
        assert_eq!(
            decode(null.pin.as_ref().unwrap()),
            PinState::Unreadable {
                raw: Value::Null,
                why: "null".into()
            }
        );
    }
}
