//! モデルの属性 (処理速度と Daybreak)。
//!
//! モデル ID は provider が受け取る実際の slug のままにし、2 つの属性は route の候補が
//! 別に持つ。同じ profile・同じ slug でも属性が違えば別の候補 (別の fallback 先) になる。
//! 閉じた列挙値だけで、任意パラメータや派生 ID は持たない。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Model processing speed. Fast consumes roughly 2 to 2.5 times the quota of standard.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum ModelSpeed {
    /// Standard processing. Does not send `service_tier`.
    #[default]
    Standard,
    /// Priority processing (`service_tier = "priority"`).
    Fast,
    /// Codex's ultrafast tier (`service_tier = "ultrafast"`). Codex only.
    Ultrafast,
}

impl ModelSpeed {
    /// 設定・表示に使うラベル。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Fast => "fast",
            Self::Ultrafast => "ultrafast",
        }
    }

    /// 既定値か (保存時に省略できるか)。
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Standard)
    }
}

/// Codex's Daybreak (`access_programs.cyber`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum DaybreakAccess {
    /// Specifies nothing. Does not send the `access_programs` key at all.
    #[default]
    Off,
    /// `daybreak_blue`.
    Blue,
    /// `daybreak_red`.
    Red,
}

impl DaybreakAccess {
    /// 設定・表示に使うラベル。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Blue => "blue",
            Self::Red => "red",
        }
    }

    /// 既定値か (保存時に省略できるか)。
    pub const fn is_default(&self) -> bool {
        matches!(self, Self::Off)
    }
}

/// The two attributes carried by a route candidate: the last two elements after the member identity (profile, actual slug, speed, Daybreak).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Default,
    Serialize,
    Deserialize,
    JsonSchema,
)]
#[serde(default, deny_unknown_fields)]
pub struct ModelAttributes {
    #[serde(skip_serializing_if = "ModelSpeed::is_default")]
    pub speed: ModelSpeed,
    #[serde(skip_serializing_if = "DaybreakAccess::is_default")]
    pub daybreak: DaybreakAccess,
}

impl ModelAttributes {
    pub const fn new(speed: ModelSpeed, daybreak: DaybreakAccess) -> Self {
        Self { speed, daybreak }
    }

    /// 両方が既定値 (standard / off) か。
    pub const fn is_default(&self) -> bool {
        self.speed.is_default() && self.daybreak.is_default()
    }
}
