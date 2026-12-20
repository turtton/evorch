//! モデルファミリ分類 (issue #49 / AC4)。
//!
//! model id から [`ModelFamily`] を純粋に分類する。分類は fail-safe であり、
//! 未知の id は常に [`ModelFamily::Unknown`] にフォールバックする。

/// model id のファミリ分類結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ModelFamily {
    /// Anthropic Claude 系。
    Claude,
    /// OpenAI の reasoning 系 (o1 / o3 / o4)。
    OpenAiReasoning,
    /// OpenAI の GPT-5 以降 (`gpt-<N>`、N ≥ 5)。
    // Frozen tool descriptions hash the serialized family. Keep the wire
    // spelling for old snapshots; config and classification use `gpt`.
    #[serde(rename = "Gpt5")]
    Gpt,
    /// Google Gemini 系。
    Gemini,
    /// Moonshot Kimi 系。
    Kimi,
    /// 分類不能 (fail-safe フォールバック)。
    Unknown,
}

impl ModelFamily {
    pub(crate) fn config_key(&self) -> &'static str {
        self.base_section_key()
            .strip_prefix("family-")
            .expect("family key prefix")
    }

    /// ファミリに対応するプリセットの base section キー。
    ///
    /// [`ModelFamily::Unknown`] は汎用プリセット `family-generic` に対応する。
    pub fn base_section_key(&self) -> &'static str {
        match self {
            ModelFamily::Claude => "family-claude",
            ModelFamily::OpenAiReasoning => "family-openai-reasoning",
            ModelFamily::Gpt => "family-gpt",
            ModelFamily::Gemini => "family-gemini",
            ModelFamily::Kimi => "family-kimi",
            ModelFamily::Unknown => "family-generic",
        }
    }
}

/// Preset name of the bundled Worker supplement for the confirmed DeepSeek IDs.
pub(super) const WORKER_DEEPSEEK_V41_FLASH_PRESET: &str = "role-worker-deepseek-v4p1-flash";
/// Catalog lookup key of that supplement (not a [`ModelFamily`] key).
pub(super) const WORKER_DEEPSEEK_V41_FLASH_SECTION: &str = "family-deepseek-v4p1-flash";

/// Whether `model_id` names one of the two confirmed DeepSeek v4.1 Flash IDs.
///
/// Prompt-internal selector for the Worker model supplement. The comparison is an
/// ASCII case-insensitive exact match on the final `/` segment, the same segment
/// [`classify`] reads. [`classify`] keeps these IDs `Unknown` / `generic`.
pub(super) fn is_deepseek_v41_flash(model_id: &str) -> bool {
    let id = model_id.rsplit('/').next().unwrap_or(model_id);
    id.eq_ignore_ascii_case("deepseek-v4.1-flash")
        || id.eq_ignore_ascii_case("deepseek-v4p1-flash-1214-ultrafast")
}

/// model id を [`ModelFamily`] に分類する純粋関数。
///
/// 判定は小文字化した id の最終パスセグメントに対して行う。runtime が選択した
/// model id は `profile/model` 形式 (例: `openai/gpt-5`) で、profile 名で
/// 前方一致を外さないため。どの規則にも一致しない場合は
/// [`ModelFamily::Unknown`] を返す (fail-safe)。
pub fn classify(model_id: &str) -> ModelFamily {
    let id = model_id
        .rsplit('/')
        .next()
        .unwrap_or(model_id)
        .to_ascii_lowercase();
    if id.contains("claude") {
        ModelFamily::Claude
    } else if config::gpt_generation(&id).is_some_and(|generation| generation >= 5) {
        ModelFamily::Gpt
    } else if id.starts_with("o1") || id.starts_with("o3") || id.starts_with("o4") {
        ModelFamily::OpenAiReasoning
    } else if id.contains("gemini") {
        ModelFamily::Gemini
    } else if id.contains("kimi") {
        ModelFamily::Kimi
    } else {
        ModelFamily::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: 既知の model id 群
    // When: classify する
    // Then: 対応するファミリに分類される
    #[test]
    fn classify_maps_known_model_ids_to_families() {
        let cases = [
            ("claude-opus-4-1", ModelFamily::Claude),
            ("CLAUDE-sonnet-4-5", ModelFamily::Claude),
            ("claude-3-5-haiku", ModelFamily::Claude),
            ("o1-preview", ModelFamily::OpenAiReasoning),
            ("o3-mini", ModelFamily::OpenAiReasoning),
            ("o4-mini", ModelFamily::OpenAiReasoning),
            ("gpt-5", ModelFamily::Gpt),
            ("gpt-5-codex", ModelFamily::Gpt),
            ("gemini-2.5-pro", ModelFamily::Gemini),
            ("GEMINI-2.0-flash", ModelFamily::Gemini),
            ("kimi-k2", ModelFamily::Kimi),
            ("kimi-latest", ModelFamily::Kimi),
        ];
        for (model_id, expected) in cases {
            assert_eq!(classify(model_id), expected, "model_id = {model_id}");
        }
    }

    // Given: profile 接頭辞付きの model id (runtime が選択する実際の形式)
    // When: classify する
    // Then: 最終パスセグメントで判定され正しいファミリに分類される
    #[test]
    fn classify_ignores_profile_prefix_in_composed_model_ids() {
        let cases = [
            ("openai/gpt-5", ModelFamily::Gpt),
            ("openai/gpt-5-codex", ModelFamily::Gpt),
            ("openai/o3-mini", ModelFamily::OpenAiReasoning),
            ("cli-proxy-api/kimi-k3", ModelFamily::Kimi),
            ("google/gemini-2.5-pro", ModelFamily::Gemini),
            ("anthropic/claude-opus-4-1", ModelFamily::Claude),
            ("unknown/deepseek-v3", ModelFamily::Unknown),
        ];
        for (model_id, expected) in cases {
            assert_eq!(classify(model_id), expected, "model_id = {model_id}");
        }
    }

    // Given: GPT-5 以降 (世代 N >= 5) の model id (gpt-6.x と将来世代、profile 接頭辞付きを含む)
    // When: classify する
    // Then: 世代の小数点以下・サフィックス・大文字小文字によらず Gpt に分類される
    #[test]
    fn classify_maps_gpt_generation_five_and_later_to_gpt5() {
        let cases = [
            "gpt-5",
            "gpt-5-codex",
            "gpt-5.1-codex",
            "gpt-5.5+fast",
            "GPT-5",
            "gpt-6-luna",
            "gpt-6-astra",
            "gpt-6.3-astra",
            "gpt-6.1-sol",
            "openai/gpt-6-astra",
            "gpt-10",
            "gpt-10-pro",
        ];
        for model_id in cases {
            assert_eq!(
                classify(model_id),
                ModelFamily::Gpt,
                "model_id = {model_id}"
            );
        }
    }

    // Given: GPT-5 未満の世代、または世代を読めない gpt 風の model id
    // When: classify する
    // Then: Unknown にフォールバックする (gpt-oss など別系統を巻き込まない)
    #[test]
    fn classify_keeps_older_or_non_generation_gpt_ids_unknown() {
        let cases = [
            "gpt-4o",
            "gpt-4.5",
            "gpt-oss-120b",
            "codex-mini-latest",
            "chatgpt-5",
            "gpt-99999999999",
        ];
        for model_id in cases {
            assert_eq!(
                classify(model_id),
                ModelFamily::Unknown,
                "model_id = {model_id}"
            );
        }
    }

    // Given: 既知の規則に一致しない model id
    // When: classify する
    // Then: Unknown にフォールバックする
    #[test]
    fn classify_unknown_ids_falls_back_to_unknown() {
        let cases = ["gpt-4o", "deepseek-v3", ""];
        for model_id in cases {
            assert_eq!(
                classify(model_id),
                ModelFamily::Unknown,
                "model_id = {model_id}"
            );
        }
    }

    // Given: Unknown ファミリ
    // When: base_section_key を取得する
    // Then: 汎用プリセット family-generic に対応する
    #[test]
    fn unknown_family_maps_to_generic_base_section() {
        assert_eq!(ModelFamily::Unknown.base_section_key(), "family-generic");
    }

    #[test]
    fn deepseek_v41_flash_selector_matches_only_the_two_confirmed_ids() {
        let matches = [
            "deepseek-v4.1-flash",
            "DEEPSEEK-V4.1-FLASH",
            "fireworks/deepseek-v4.1-flash",
            "deepseek-v4p1-flash-1214-ultrafast",
            "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
            "a/b/DEEPSEEK-V4P1-FLASH-1214-ULTRAFAST",
        ];
        for model_id in matches {
            assert!(is_deepseek_v41_flash(model_id), "model_id = {model_id}");
        }
        let others = [
            "",
            "deepseek",
            "deepseek-v4-flash",
            "deepseek-v4.1-pro",
            "deepseek-v4.1-flash-extra",
            "deepseek-v4.1-flash ",
            "xdeepseek-v4.1-flash",
            "deepseek-v4p1-flash-1214",
            "deepseek-v4p1-flash-1214-ultrafast-fast",
            "deepseek-v4.1-flash/other",
            "fireworks/deepseek-v4-flash",
        ];
        for model_id in others {
            assert!(!is_deepseek_v41_flash(model_id), "model_id = {model_id}");
        }
        for model_id in [
            "deepseek-v4.1-flash",
            "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
        ] {
            assert_eq!(classify(model_id), ModelFamily::Unknown);
        }
    }
}
