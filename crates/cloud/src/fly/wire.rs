//! The parts of Fly's JSON that are read.
//!
//! A required field has no default and is not an `Option`, so a response without it is
//! malformed. Everything optional is kept as a [`Value`] and judged where it is used.

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{EnvState, EnvironmentId, EnvironmentInfo, MachineCheck, SpendLimit};

/// The memory evorch asks for, in GB (ADR 0056 §7).
pub(super) const MAX_RAM_GB: u64 = 32;

/// `value` as a `T`, only from a JSON object (serde would also take an array).
pub(super) fn object<T: DeserializeOwned>(value: Value) -> Option<T> {
    value
        .is_object()
        .then(|| serde_json::from_value(value).ok())
        .flatten()
}

#[derive(Deserialize)]
pub(super) struct SpriteRecord {
    pub(super) name: String,
    #[serde(default, rename = "ref")]
    reference: Option<Value>,
    #[serde(default)]
    status: Option<Value>,
    #[serde(default)]
    config: Option<Value>,
    #[serde(default)]
    spend_limit: Option<Value>,
}

impl SpriteRecord {
    /// A record with a name.
    pub(super) fn parse(value: Value) -> Option<Self> {
        object::<Self>(value).filter(|record| !record.name.trim().is_empty())
    }

    /// The reference usage rows use.
    pub(super) fn reference(&self) -> Option<&str> {
        self.reference.as_ref()?.as_str()
    }

    pub(super) fn info(&self) -> EnvironmentInfo {
        EnvironmentInfo {
            id: EnvironmentId::new(self.name.clone()),
            state: self.state(),
            machine: self.machine(),
        }
    }

    fn state(&self) -> EnvState {
        match self.status.as_ref().and_then(Value::as_str) {
            Some("running") => EnvState::Awake,
            Some("cold" | "warm" | "suspended") => EnvState::Asleep,
            Some("deleting") => EnvState::Transitioning,
            Some("error") => EnvState::Failed,
            _ => EnvState::Unknown,
        }
    }

    fn machine(&self) -> MachineCheck {
        let field = |name: &str| {
            self.config
                .as_ref()
                .and_then(|config| config.get(name))
                .filter(|value| !value.is_null())
        };
        let ram = field("max_ram_gb").map(|value| value.as_u64() == Some(MAX_RAM_GB));
        let disk = field("ephemeral_disk").map(|value| value.as_bool() == Some(false));
        match (ram, disk) {
            (Some(false), _) | (_, Some(false)) => MachineCheck::Mismatch,
            (Some(true), Some(true)) => MachineCheck::Verified,
            _ => MachineCheck::NotReported,
        }
    }

    /// The configured limit; `None` when the field has an unexpected form.
    pub(super) fn spend_limit(&self) -> Option<SpendLimit> {
        let Some(limit) = &self.spend_limit else {
            return Some(SpendLimit::NotReported);
        };
        match limit.as_object()?.get("amount_cents") {
            None | Some(Value::Null) => Some(SpendLimit::NotReported),
            Some(amount) => amount
                .as_u64()
                .map(|usd_cents| SpendLimit::Limit { usd_cents }),
        }
    }
}

/// One page of `GET /v1/sprites`.
#[derive(Deserialize)]
pub(super) struct Page {
    pub(super) sprites: Vec<Value>,
    pub(super) has_more: bool,
    #[serde(default)]
    pub(super) next_continuation_token: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Usage {
    pub(super) usage: Vec<Value>,
    pub(super) partial: bool,
}

/// A row of the organization usage grouped by sprite.
#[derive(Deserialize)]
pub(super) struct UsageRow {
    pub(super) sprite_ref: String,
}

/// One NDJSON line.
#[derive(Deserialize)]
pub(super) struct Event {
    #[serde(rename = "type")]
    pub(super) kind: String,
    #[serde(default)]
    pub(super) data: Option<Value>,
    #[serde(default)]
    pub(super) status: Option<Value>,
    #[serde(default)]
    pub(super) name: Option<Value>,
    #[serde(default)]
    pub(super) sprite: Option<Value>,
    #[serde(default)]
    pub(super) sprite_name: Option<Value>,
}
