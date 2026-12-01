//! モデルの属性 (処理速度と Daybreak)。
//!
//! モデル ID は provider が受け取る実際の slug のままにし、2 つの属性は route の候補が
//! 別に持つ。同じ profile・同じ slug でも属性が違えば別の候補 (別の fallback 先) になる。
//! 閉じた列挙値だけで、任意パラメータや派生 ID は持たない。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// モデル処理速度。Fast のクォータ消費は標準の約 2〜2.5 倍。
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
    /// 標準処理。`service_tier` を送らない。
    #[default]
    Standard,
    /// 優先処理 (`service_tier = "priority"`)。
    Fast,
    /// Codex の ultrafast tier (`service_tier = "ultrafast"`)。Codex 専用。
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

/// Codex の Daybreak (`access_programs.cyber`)。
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
    /// 何も指定しない。`access_programs` をキーごと送らない。
    #[default]
    Off,
    /// `daybreak_blue`。
    Blue,
    /// `daybreak_red`。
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

/// route の候補が持つ 2 つの属性。メンバー識別 (profile、実 slug、速度、Daybreak) の後ろ 2 要素。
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
