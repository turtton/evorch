//! システムプロンプトカタログ (issue #49 / AC3, AC7, AC10)。
//!
//! ロール・ファミリ・カテゴリ別のプロンプト部品を保持し、構築時に必須部品の
//! 完全性を検証する。そのため provider 呼び出しより前に、欠落が型付きエラー
//! として表面化する (fail-closed by construction)。

use std::collections::{BTreeMap, BTreeSet};

use agents::Role;

use crate::compose::FrozenImageTargets;
use crate::prompt::assembly::{PromptPartKind, SystemPromptInput, assemble_system_prompt_parts};
use crate::prompt::family::{
    ModelFamily, WORKER_DEEPSEEK_V41_FLASH_PRESET, WORKER_DEEPSEEK_V41_FLASH_SECTION, classify,
    is_deepseek_v41_flash,
};
use crate::prompt::key_triggers::{TriggerSource, offered_triggers};
use crate::prompt::model_preset::{
    FrozenBody, InitialPromptSelection, ModelPresetSource, PresetRef, Selection, Table,
};

/// カタログの構築・参照で起こるエラー。
///
/// Display はロール名・キー名・カテゴリ名など識別子のみを含み、プロンプト
/// 本文を一切含まない。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SystemPromptCatalogError {
    /// 必須のロール baseline が未登録。
    #[error("ロール '{role}' のベースラインが登録されていません")]
    MissingRoleBaseline {
        /// 欠落していたロール名。
        role: String,
    },

    /// 必須のファミリセクションが未登録。
    #[error("ファミリセクション '{key}' が登録されていません")]
    MissingFamilySection {
        /// 欠落していたファミリセクションのキー。
        key: String,
    },

    /// 未登録のカテゴリが要求された。
    #[error("未知のカテゴリです: {category}")]
    UnknownCategory {
        /// 未登録だったカテゴリ名。
        category: String,
    },
    #[error("{0}")]
    ModelPreset(String),
}

/// 必須キー導出に使う [`ModelFamily`] の全 variant。
pub(super) const ALL_FAMILIES: [ModelFamily; 6] = [
    ModelFamily::Claude,
    ModelFamily::OpenAiReasoning,
    ModelFamily::Gpt,
    ModelFamily::Gemini,
    ModelFamily::Kimi,
    ModelFamily::Unknown,
];

/// 必須部品の完全性検証対象となるロール一覧 (ADR 0002)。
const ALL_ROLES: [Role; 4] = [
    Role::Orchestrator,
    Role::Explorer,
    Role::Worker,
    Role::Reviewer,
];

/// ロール・ファミリ・カテゴリ別のシステムプロンプト部品を保持するカタログ。
// allow: SIZE_OK — タスク仕様により unit tests をモジュール内に維持するため
// test コード込みで純 LOC が 250 を超える。production 本体のみなら 250 未満。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPromptCatalog {
    role_baselines: BTreeMap<String, String>,
    family_sections: BTreeMap<String, String>,
    role_family_sections: BTreeMap<(String, String), AppendixPart>,
    category_overlays: BTreeMap<String, String>,
    appendices: BTreeMap<String, AppendixPart>,
    category_appendices: BTreeMap<(String, String), AppendixPart>,
    model_presets: BTreeMap<String, String>,
    user_overrides: BTreeSet<String>,
    triggers: Vec<TriggerSource>,
}

impl SystemPromptCatalog {
    /// [`SystemPromptCatalogBuilder`] を開始する。
    pub fn builder() -> SystemPromptCatalogBuilder {
        SystemPromptCatalogBuilder::default()
    }

    /// システムプロンプトを解決する純粋関数 (AC3, AC10)。
    ///
    /// - `model_id` からファミリを分類し、対応する family section を選ぶ。
    /// - `category` が指定され、未登録なら型付きエラーになる。
    /// - appendix はロール名をキーに内部 lookup し、未登録なら省略する。
    ///   `(role, category)` でカテゴリスコープの appendix
    ///   ([`SystemPromptCatalogBuilder::category_appendix`]) が登録されて
    ///   いればロールレベルより優先する。これは config の per-field
    ///   category-beats-role マージ規約と同じ優先順位である。
    ///   設計判断: appendix のキーはこのシグネチャから導出できるロール名と
    ///   する。resolver がよりリッチなキーを持つテキストを解決済みで渡す
    ///   ケースは [`assemble_system_prompt`] を直接使う。
    pub fn system_prompt_for(
        &self,
        role: Role,
        category: Option<&str>,
        model_id: &str,
    ) -> Result<String, SystemPromptCatalogError> {
        Ok(self
            .system_prompt_sections_for(role, category, model_id)?
            .into_iter()
            .map(|section| section.text)
            .collect::<Vec<_>>()
            .join("\n\n"))
    }

    /// [`Self::system_prompt_for`] の連結前セクションを由来付きで返す。
    ///
    /// 各セクションの `text` を空行 1 つで連結した結果は
    /// [`Self::system_prompt_for`] とバイト単位で一致する。
    ///
    /// ロール × ファミリの section
    /// ([`SystemPromptCatalogBuilder::role_family_section`]) は `category` が
    /// `None` のときだけ付く。カテゴリ付きの run は overlay が振る舞いを決める
    /// ため、ロールの base binding (カテゴリなし) にだけ適用する。
    /// Worker のモデル専用補足 (`role-worker-deepseek-v4p1-flash`) だけは例外で、
    /// カテゴリの有無にかかわらず `RoleFamily` 位置に付く。
    /// モデルチェーンは `model_id` 1 つとして扱う。
    pub fn system_prompt_sections_for(
        &self,
        role: Role,
        category: Option<&str>,
        model_id: &str,
    ) -> Result<Vec<CatalogSection>, SystemPromptCatalogError> {
        self.system_prompt_sections_for_chain(role, category, model_id, &[])
    }

    /// Like [`Self::system_prompt_sections_for`], with the default selected for
    /// this member, not for the entire chain. Run composition freezes all members
    /// using `freeze_model_presets` and changes only those two sections at fallback.
    pub fn system_prompt_sections_for_chain(
        &self,
        role: Role,
        category: Option<&str>,
        model_id: &str,
        _chain: &[String],
    ) -> Result<Vec<CatalogSection>, SystemPromptCatalogError> {
        self.system_prompt_sections_hiding(role, category, model_id, &Default::default())
    }

    /// [`Self::system_prompt_sections_for`] for a run that is not offered the delegation
    /// targets `hidden` names.
    pub(crate) fn system_prompt_sections_hiding(
        &self,
        role: Role,
        category: Option<&str>,
        model_id: &str,
        hidden: &FrozenImageTargets,
    ) -> Result<Vec<CatalogSection>, SystemPromptCatalogError> {
        let family = classify(model_id);
        let role_baseline = self.role_baselines.get(role.name()).ok_or_else(|| {
            SystemPromptCatalogError::MissingRoleBaseline {
                role: role.name().to_owned(),
            }
        })?;
        let family_section = self
            .family_sections
            .get(family.base_section_key())
            .ok_or_else(|| SystemPromptCatalogError::MissingFamilySection {
                key: family.base_section_key().to_owned(),
            })?;
        let category_overlay = category
            .map(|category| {
                self.category_overlays
                    .get(category)
                    .map(String::as_str)
                    .ok_or_else(|| SystemPromptCatalogError::UnknownCategory {
                        category: category.to_owned(),
                    })
            })
            .transpose()?;
        let scoped_appendix = category.and_then(|category| {
            self.category_appendices
                .get(&(role.name().to_lowercase(), category.to_owned()))
        });
        let appendix = scoped_appendix.or_else(|| self.appendices.get(role.name()));
        let role_family = self.default_preset(role, category, family).or_else(|| {
            let supplement = self.model_supplement(role, model_id)?;
            (appendix.and_then(|part| part.preset.as_deref())
                != Some(WORKER_DEEPSEEK_V41_FLASH_PRESET))
            .then_some(supplement)
        });
        let parts = assemble_system_prompt_parts(&SystemPromptInput {
            role,
            category,
            family,
            role_baseline,
            family_section,
            role_family_section: role_family.map(|part| part.text.as_str()),
            category_overlay,
            appendix: appendix.map(|part| part.text.as_str()),
            triggers: &offered_triggers(&self.triggers, hidden),
        });
        Ok(parts
            .into_iter()
            .map(|(kind, text)| CatalogSection {
                kind,
                preset: match kind {
                    PromptPartKind::RoleBaseline => {
                        Some(format!("role-{}", role.name().to_lowercase()))
                    }
                    PromptPartKind::ModelFamily => Some(family.base_section_key().to_owned()),
                    PromptPartKind::RoleFamily => role_family.and_then(|part| part.preset.clone()),
                    PromptPartKind::CategoryOverlay => category.map(category_overlay_preset),
                    PromptPartKind::IntentGate => None,
                    PromptPartKind::Appendix => appendix.and_then(|part| part.preset.clone()),
                },
                text,
            })
            .collect())
    }

    fn default_preset(
        &self,
        role: Role,
        category: Option<&str>,
        family: ModelFamily,
    ) -> Option<&AppendixPart> {
        if category.is_some() {
            return None;
        }
        self.role_family_sections.get(&(
            role.name().to_lowercase(),
            family.base_section_key().to_owned(),
        ))
    }

    /// The Worker supplement for the confirmed DeepSeek IDs. It is stored under
    /// its own lookup key, so `default_preset` and its category-less condition
    /// stay unchanged.
    fn model_supplement(&self, role: Role, model_id: &str) -> Option<&AppendixPart> {
        if role != Role::Worker || !is_deepseek_v41_flash(model_id) {
            return None;
        }
        self.role_family_sections.get(&(
            role.name().to_lowercase(),
            WORKER_DEEPSEEK_V41_FLASH_SECTION.to_owned(),
        ))
    }

    pub(crate) fn freeze_model_presets(
        &self,
        role: Role,
        category: Option<&str>,
        selected: &InitialPromptSelection,
    ) -> Result<Table, SystemPromptCatalogError> {
        let mut bodies = BTreeMap::new();
        let mut families = BTreeMap::new();
        let binding = &selected.binding;
        let address = category.map_or_else(
            || format!("agents.{}", role.name().to_lowercase()),
            |category| {
                format!(
                    "agents.{}.categories.{category}",
                    role.name().to_lowercase()
                )
            },
        );
        let error = |message: String| {
            SystemPromptCatalogError::ModelPreset(format!("{address}: {message}"))
        };
        let common = category
            .and_then(|category| {
                self.category_appendices
                    .get(&(role.name().to_lowercase(), category.to_owned()))
            })
            .or_else(|| self.appendices.get(role.name()))
            .and_then(|appendix| appendix.preset.as_deref());
        let check_common = |name: &str, location: &str| -> Result<(), SystemPromptCatalogError> {
            if common == Some(name) {
                return Err(error(format!(
                    "preset `{name}` is specified both as the common preset and as {location}"
                )));
            }
            Ok(())
        };
        let frozen = |name: &str, body: &str| FrozenBody {
            text: body.trim_end().to_owned(),
            user_override: self.user_overrides.contains(name),
        };
        let explicit_body = |name: &str, location: &str| {
            self.model_presets
                .get(name)
                .map(|body| frozen(name, body))
                .ok_or_else(|| error(format!("{location}: preset `{name}` was not resolved")))
        };
        for family in ALL_FAMILIES {
            let key = family.config_key();
            let section = family.base_section_key();
            bodies.insert(
                section.to_owned(),
                frozen(section, &self.family_sections[section]),
            );
            let preset = if let Some(name) = binding.family_presets.get(key) {
                let location = format!("family_presets.{key}");
                check_common(name, &location)?;
                if !bodies.contains_key(name) {
                    bodies.insert(name.clone(), explicit_body(name, &location)?);
                }
                Some(PresetRef {
                    name: name.clone(),
                    source: ModelPresetSource::Family,
                })
            } else if let Some(default) = self.default_preset(role, category, family)
                && let Some(name) = &default.preset
            {
                check_common(name, &format!("the built-in default for {key}"))?;
                bodies
                    .entry(name.clone())
                    .or_insert_with(|| frozen(name, &default.text));
                Some(PresetRef {
                    name: name.clone(),
                    source: ModelPresetSource::Default,
                })
            } else {
                None
            };
            families.insert(
                key.to_owned(),
                Selection {
                    family: key.to_owned(),
                    preset,
                },
            );
        }
        let mut members = BTreeMap::new();
        for member in &selected.members {
            let target = member.target.member_key();
            let mut selection = families[classify(&member.target.model_id).config_key()].clone();
            if let Some(name) = &binding.models[member.entry].preset {
                let location = format!("route `{}` entry [{}].preset", member.route, member.entry);
                check_common(name, &location)?;
                if !bodies.contains_key(name) {
                    bodies.insert(name.clone(), explicit_body(name, &location)?);
                }
                selection.preset = Some(PresetRef {
                    name: name.clone(),
                    source: ModelPresetSource::Entry,
                });
            }
            if let Some(previous) = members.insert(target, selection.clone())
                && previous.preset.as_ref().map(|p| &p.name)
                    != selection.preset.as_ref().map(|p| &p.name)
            {
                return Err(error(format!(
                    "route `{}` selects a conflicting preset for target `{}/{}`",
                    member.route, member.target.profile, member.target.model_id
                )));
            }
        }
        let uses_default = |model: &str, explicit: bool| {
            role == Role::Worker
                && !explicit
                && is_deepseek_v41_flash(model)
                && families[classify(model).config_key()].preset.is_none()
        };
        let explicit_entry =
            |member: &routing::ChainMember| binding.models[member.entry].preset.is_some();
        let needs_model_default = common != Some(WORKER_DEEPSEEK_V41_FLASH_PRESET)
            && (uses_default(
                &selected.target.model_id,
                selected.member.as_ref().is_some_and(explicit_entry),
            ) || selected
                .members
                .iter()
                .any(|member| uses_default(&member.target.model_id, explicit_entry(member))));
        let model_default = if needs_model_default {
            self.role_family_sections
                .get(&(
                    "worker".to_owned(),
                    WORKER_DEEPSEEK_V41_FLASH_SECTION.to_owned(),
                ))
                .map(|part| {
                    let name = WORKER_DEEPSEEK_V41_FLASH_PRESET.to_owned();
                    bodies
                        .entry(name.clone())
                        .or_insert_with(|| frozen(&name, &part.text));
                    Selection {
                        family: "generic".to_owned(),
                        preset: Some(PresetRef {
                            name,
                            source: ModelPresetSource::Default,
                        }),
                    }
                })
        } else {
            None
        };
        Ok(Table {
            families,
            bodies,
            members: members.into_iter().collect(),
            model_default,
        })
    }
}

/// カタログが返す連結前セクション。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSection {
    /// セクション種別。
    pub kind: PromptPartKind,
    /// 本文の解決元 preset 名 (生成テキストや名前なしで登録された appendix は None)。
    pub preset: Option<String>,
    /// 末尾余白を除去済みの本文。
    pub text: String,
}

/// 登録済み appendix 本文と、解決元 preset 名。
#[derive(Debug, Clone, PartialEq, Eq)]
struct AppendixPart {
    preset: Option<String>,
    text: String,
}

/// カテゴリ名から overlay preset 名を引く (未登録カテゴリは `category-<name>` 規約)。
fn category_overlay_preset(category: &str) -> String {
    config::agent_categories::overlay_preset_for(category)
        .map_or_else(|| format!("category-{category}"), str::to_owned)
}

/// [`SystemPromptCatalog`] のビルダー。部品を登録し、`build` で完全性を
/// 検証した上でカタログを構築する。
#[derive(Debug, Default)]
pub struct SystemPromptCatalogBuilder {
    role_baselines: BTreeMap<String, String>,
    family_sections: BTreeMap<String, String>,
    role_family_sections: BTreeMap<(String, String), AppendixPart>,
    category_overlays: BTreeMap<String, String>,
    appendices: BTreeMap<String, AppendixPart>,
    category_appendices: BTreeMap<(String, String), AppendixPart>,
    model_presets: BTreeMap<String, String>,
    user_overrides: BTreeSet<String>,
    triggers: Vec<TriggerSource>,
}

impl SystemPromptCatalogBuilder {
    pub(super) fn model_preset_sources(
        mut self,
        presets: BTreeMap<String, String>,
        overrides: BTreeSet<String>,
    ) -> Self {
        self.model_presets = presets;
        self.user_overrides = overrides;
        self
    }
    /// ロールの baseline セクションを登録する (4 ロール全分が必須)。
    pub fn role_baseline(mut self, role: Role, text: impl Into<String>) -> Self {
        self.role_baselines
            .insert(role.name().to_owned(), text.into());
        self
    }

    /// ファミリセクションを登録する (6 キー全てが必須)。
    pub fn family_section(mut self, key: impl Into<String>, text: impl Into<String>) -> Self {
        self.family_sections.insert(key.into(), text.into());
        self
    }

    /// ロール × ファミリの section を登録する (任意)。
    ///
    /// `family_key` は [`ModelFamily::base_section_key`] の値 (例: `family-gpt`)、
    /// またはモデル専用補足の内部キー (`family-deepseek-v4p1-flash`)。
    /// `preset` は解決元 preset 名で、セクションの由来として返る。
    pub fn role_family_section(
        mut self,
        role: Role,
        family_key: impl Into<String>,
        preset: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.role_family_sections.insert(
            (role.name().to_lowercase(), family_key.into()),
            AppendixPart {
                preset: Some(preset.into()),
                text: text.into(),
            },
        );
        self
    }

    /// カテゴリ overlay を登録する (任意。未登録カテゴリの参照はエラー)。
    pub fn category_overlay(
        mut self,
        category: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.category_overlays.insert(category.into(), text.into());
        self
    }

    /// ロールの appendix を登録する (任意)。
    pub fn appendix(mut self, role: Role, text: impl Into<String>) -> Self {
        self.appendices.insert(
            role.name().to_owned(),
            AppendixPart {
                preset: None,
                text: text.into(),
            },
        );
        self
    }

    /// 解決元 preset 名付きでロールの appendix を登録する (任意)。
    pub fn appendix_preset(
        mut self,
        role: Role,
        preset: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.appendices.insert(
            role.name().to_owned(),
            AppendixPart {
                preset: Some(preset.into()),
                text: text.into(),
            },
        );
        self
    }

    /// カテゴリスコープの appendix を登録する (任意)。
    ///
    /// `(ロール名小文字, category)` をキーに保持し、`system_prompt_for` で
    /// 同一ロールのロールレベル appendix ([`Self::appendix`]) より優先される。
    pub fn category_appendix(
        mut self,
        role: Role,
        category: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.category_appendices.insert(
            (role.name().to_lowercase(), category.into()),
            AppendixPart {
                preset: None,
                text: text.into(),
            },
        );
        self
    }

    /// 解決元 preset 名付きでカテゴリスコープの appendix を登録する (任意)。
    pub fn category_appendix_preset(
        mut self,
        role: Role,
        category: impl Into<String>,
        preset: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        self.category_appendices.insert(
            (role.name().to_lowercase(), category.into()),
            AppendixPart {
                preset: Some(preset.into()),
                text: text.into(),
            },
        );
        self
    }

    /// keyTriggers のソース一覧を登録する (既定は空)。
    pub fn triggers(mut self, triggers: Vec<TriggerSource>) -> Self {
        self.triggers = triggers;
        self
    }

    /// 必須部品の完全性を検証し、カタログを構築する。
    ///
    /// 検証はロール (固定順) → ファミリ ([`ALL_FAMILIES`] 順) のどちらか
    /// 最初の欠落を型付きエラーで報告する。
    pub fn build(self) -> Result<SystemPromptCatalog, SystemPromptCatalogError> {
        for role in ALL_ROLES {
            if !self.role_baselines.contains_key(role.name()) {
                return Err(SystemPromptCatalogError::MissingRoleBaseline {
                    role: role.name().to_owned(),
                });
            }
        }
        for family in ALL_FAMILIES {
            let key = family.base_section_key();
            if !self.family_sections.contains_key(key) {
                return Err(SystemPromptCatalogError::MissingFamilySection {
                    key: key.to_owned(),
                });
            }
        }
        Ok(SystemPromptCatalog {
            role_baselines: self.role_baselines,
            family_sections: self.family_sections,
            role_family_sections: self.role_family_sections,
            category_overlays: self.category_overlays,
            appendices: self.appendices,
            category_appendices: self.category_appendices,
            model_presets: self.model_presets,
            user_overrides: self.user_overrides,
            triggers: self.triggers,
        })
    }
}

#[cfg(test)]
mod tests {
    use agents::Role;

    use crate::prompt::SystemPromptCatalog;
    use crate::prompt::SystemPromptCatalogBuilder;
    use crate::prompt::SystemPromptCatalogError;
    use crate::prompt::TriggerSource;

    const SENTINEL: &str = "PROMPT-BODY-SENTINEL-この文字列は本文です";

    fn complete_builder() -> SystemPromptCatalogBuilder {
        SystemPromptCatalog::builder()
            .role_baseline(Role::Orchestrator, format!("ORCH-BASELINE {SENTINEL}"))
            .role_baseline(Role::Explorer, format!("EXPLORER-BASELINE {SENTINEL}"))
            .role_baseline(Role::Worker, format!("WORKER-BASELINE {SENTINEL}"))
            .role_baseline(Role::Reviewer, format!("REVIEWER-BASELINE {SENTINEL}"))
            .family_section("family-claude", format!("CLAUDE-SECTION {SENTINEL}"))
            .family_section(
                "family-openai-reasoning",
                format!("REASONING-SECTION {SENTINEL}"),
            )
            .family_section("family-gpt", format!("GPT5-SECTION {SENTINEL}"))
            .family_section("family-gemini", format!("GEMINI-SECTION {SENTINEL}"))
            .family_section("family-kimi", format!("KIMI-SECTION {SENTINEL}"))
            .family_section("family-generic", format!("GENERIC-SECTION {SENTINEL}"))
            .category_overlay("bug", format!("BUG-OVERLAY {SENTINEL}"))
            .appendix(Role::Orchestrator, format!("ORCH-APPENDIX {SENTINEL}"))
            .triggers(vec![TriggerSource {
                name: "Orchestrator".to_owned(),
                description: "orchestrator-summary".to_owned(),
            }])
    }

    #[test]
    fn hiding_the_looker_takes_its_trigger_out_of_the_system_prompt() {
        let catalog = complete_builder()
            .triggers(crate::prompt::default_role_triggers())
            .build()
            .unwrap();
        let prompt = |looker_hidden| {
            let hidden = crate::compose::FrozenImageTargets {
                multimodal_looker: looker_hidden,
                worker_visual: false,
            };
            catalog
                .system_prompt_sections_hiding(Role::Orchestrator, None, "gpt-5", &hidden)
                .unwrap()
                .into_iter()
                .map(|section| section.text)
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        let shown = prompt(false);
        assert_eq!(
            shown,
            catalog
                .system_prompt_for(Role::Orchestrator, None, "gpt-5")
                .unwrap()
        );

        let line = shown
            .lines()
            .find(|line| line.starts_with("- MultimodalLooker:"))
            .unwrap();
        assert_eq!(prompt(true), shown.replace(&format!("{line}\n"), ""));
    }

    #[test]
    fn model_presets_follow_entry_and_family_precedence_without_borrowing_scope() {
        use crate::prompt::model_preset::ModelPresetSource;
        let builder = complete_builder()
            .role_family_section(Role::Reviewer, "family-gpt", "role-reviewer-gpt", "default")
            .model_preset_sources(
                [
                    ("entry".into(), "entry body".into()),
                    ("family".into(), "family body".into()),
                ]
                .into(),
                ["entry".into()].into(),
            );
        let catalog = builder.build().unwrap();
        let cfg = config::Config::load_standalone_text(
            r#"
            [agents.reviewer]
            models = [{route = "main", preset = "entry"}, {route = "backup"}]
            family_presets = { gpt = "family" }
        "#,
        )
        .unwrap();
        let make_member = |entry, name: &str, model: &str| routing::ChainMember {
            entry,
            route: name.into(),
            target: routing::ResolvedRoute {
                profile: "profile".into(),
                model_id: model.into(),
                attributes: Default::default(),
            },
            reasoning_effort: None,
        };
        let main = make_member(0, "main", "gpt-6.2-sol");
        let fast =
            config::ModelAttributes::new(config::ModelSpeed::Fast, config::DaybreakAccess::Off);
        let mut backup = make_member(1, "backup", "gpt-6.2-sol");
        backup.target.attributes = fast;
        let mut start = crate::InitialPromptSelection {
            target: main.target.clone(),
            member: Some(main.clone()),
            members: vec![main.clone(), backup],
            binding: cfg.agents.binding_for("reviewer", None).unwrap(),
        };
        let table = catalog
            .freeze_model_presets(Role::Reviewer, None, &start)
            .unwrap();
        let entry = table.initial(&start).preset.unwrap();
        assert_eq!(entry.name, "entry");
        assert_eq!(entry.source, ModelPresetSource::Entry);
        assert!(table.bodies[&entry.name].user_override);
        assert_eq!(table.members[1].1.preset.as_ref().unwrap().name, "family");

        start.member = None;
        let explicit = table.initial(&start).preset.unwrap();
        assert_eq!(explicit.source, ModelPresetSource::Family);
        assert_eq!(explicit.name, "family");

        start.binding = cfg
            .agents
            .binding_for("reviewer", Some("plan-review"))
            .unwrap();
        let category = catalog
            .freeze_model_presets(Role::Reviewer, Some("plan-review"), &start)
            .unwrap();
        assert!(category.initial(&start).preset.is_none());
        start.member = Some(main);
        assert_eq!(category.initial(&start).preset.unwrap().name, "entry");

        start.binding = cfg.agents.binding_for("reviewer", None).unwrap();
        // Two rows of one chain entry that differ only by speed are two members of that entry,
        // each fixed to the entry's preset.
        let mut same_entry = make_member(0, "main", "gpt-6.2-sol");
        same_entry.target.attributes = fast;
        let with_fast_row = vec![start.members[0].clone(), same_entry];
        let kept = crate::InitialPromptSelection {
            members: with_fast_row,
            target: start.target.clone(),
            member: start.member.clone(),
            binding: start.binding.clone(),
        };
        let table = catalog
            .freeze_model_presets(Role::Reviewer, None, &kept)
            .unwrap();
        assert_eq!(table.members.len(), 2, "one row per distinct member");
        assert!(table.members.iter().all(|(_, selection)| {
            selection.preset.as_ref().map(|preset| preset.name.as_str()) == Some("entry")
        }));
        start.members[1].target.attributes = Default::default();
        let failure = catalog
            .freeze_model_presets(Role::Reviewer, None, &start)
            .unwrap_err()
            .to_string();
        assert!(failure.contains("conflicting preset"));
        assert!(failure.contains("profile/gpt-6.2-sol"));
        assert!(!failure.contains("entry body"));
    }

    // Given: 必須部品が欠けたビルダー (Worker baseline 欠落)
    // When: build する
    // Then: 型付きエラーで欠落ロール名を報告する
    #[test]
    fn catalog_build_fails_typed_when_required_text_missing() {
        let missing_role = SystemPromptCatalog::builder()
            .role_baseline(Role::Orchestrator, "ORCH")
            .role_baseline(Role::Explorer, "EXPLORER")
            .role_baseline(Role::Reviewer, "REVIEWER")
            .build();
        assert!(matches!(
            missing_role,
            Err(SystemPromptCatalogError::MissingRoleBaseline { role }) if role == "Worker"
        ));

        let missing_family = SystemPromptCatalog::builder()
            .role_baseline(Role::Orchestrator, "ORCH")
            .role_baseline(Role::Explorer, "EXPLORER")
            .role_baseline(Role::Worker, "WORKER")
            .role_baseline(Role::Reviewer, "REVIEWER")
            .family_section("family-claude", "CLAUDE")
            .family_section("family-openai-reasoning", "REASONING")
            .family_section("family-gpt", "GPT5")
            .family_section("family-kimi", "KIMI")
            .family_section("family-generic", "GENERIC")
            .build();
        assert!(matches!(
            missing_family,
            Err(SystemPromptCatalogError::MissingFamilySection { key }) if key == "family-gemini"
        ));
    }

    // Given: 登録本文にセンチネルを含むカタログでエラーを起こす
    // When: エラーの Display を見る
    // Then: 本文 (センチネル) を一切含まない
    #[test]
    fn catalog_error_display_never_contains_prompt_body() {
        let build_error = SystemPromptCatalog::builder()
            .role_baseline(Role::Orchestrator, format!("ORCH {SENTINEL}"))
            .role_baseline(Role::Explorer, format!("EXPLORER {SENTINEL}"))
            .role_baseline(Role::Worker, format!("WORKER {SENTINEL}"))
            .role_baseline(Role::Reviewer, format!("REVIEWER {SENTINEL}"))
            .family_section("family-claude", format!("CLAUDE {SENTINEL}"))
            .build()
            .expect_err("family 欠落で失敗するはずです");
        assert!(!build_error.to_string().contains(SENTINEL));

        let catalog = complete_builder()
            .build()
            .expect("完全なカタログは構築できるはずです");
        let unknown_category = catalog
            .system_prompt_for(Role::Explorer, Some("no-such-category"), "claude-opus-4-1")
            .expect_err("未登録カテゴリで失敗するはずです");
        assert!(!unknown_category.to_string().contains(SENTINEL));
    }

    // Given: ファミリごとに異なるセクション本文を持つカタログ
    // When: model_id を変えて system_prompt_for する
    // Then: 分類されたファミリのセクション本文が選択される
    #[test]
    fn system_prompt_for_selects_family_section_by_model_id() {
        let catalog = complete_builder()
            .build()
            .expect("完全なカタログは構築できるはずです");

        let cases = [
            ("claude-opus-4-1", "CLAUDE-SECTION"),
            ("gpt-5", "GPT5-SECTION"),
            ("o3-mini", "REASONING-SECTION"),
            ("gemini-2.5-pro", "GEMINI-SECTION"),
            ("kimi-k2", "KIMI-SECTION"),
            ("unknown-model", "GENERIC-SECTION"),
        ];
        for (model_id, section_marker) in cases {
            let prompt = catalog
                .system_prompt_for(Role::Explorer, None, model_id)
                .expect("登録済みの部品のみを参照するはずです");
            assert!(
                prompt.contains(section_marker),
                "model_id = {model_id} は {section_marker} を選ぶはずです"
            );
        }
    }

    // Given: 完全なカタログ
    // When: 未登録のカテゴリで system_prompt_for する
    // Then: 型付きエラーでカテゴリ名を報告する
    #[test]
    fn system_prompt_for_unknown_category_is_typed_error() {
        let catalog = complete_builder()
            .build()
            .expect("完全なカタログは構築できるはずです");

        let error = catalog
            .system_prompt_for(Role::Worker, Some("no-such-category"), "claude-opus-4-1")
            .expect_err("未登録カテゴリで失敗するはずです");
        assert!(matches!(
            error,
            SystemPromptCatalogError::UnknownCategory { category } if category == "no-such-category"
        ));
    }

    // Given: ロールレベル appendix と Orchestrator/bug スコープ appendix の両方を
    //        持つカタログ
    // When: Orchestrator / bug で system_prompt_for する
    // Then: カテゴリスコープの本文が採用され、ロールレベルの本文は置き換わる
    //       (config の per-field category-beats-role 規約と同じ優先順位)
    #[test]
    fn system_prompt_for_prefers_category_scoped_appendix_over_role_level() {
        let catalog = complete_builder()
            .category_appendix(
                Role::Orchestrator,
                "bug",
                format!("SCOPED-APPENDIX {SENTINEL}"),
            )
            .build()
            .expect("完全なカタログは構築できるはずです");

        let prompt = catalog
            .system_prompt_for(Role::Orchestrator, Some("bug"), "claude-opus-4-1")
            .expect("登録済みの部品のみを参照するはずです");

        assert!(
            prompt.ends_with(&format!("SCOPED-APPENDIX {SENTINEL}")),
            "appendix レイヤーはカテゴリスコープの本文のはずです"
        );
        assert!(
            !prompt.contains(&format!("ORCH-APPENDIX {SENTINEL}")),
            "ロールレベルの本文はスコープ優先で置き換わるはずです"
        );
    }

    // Given: preset 名付きのロール appendix とカテゴリスコープ appendix
    // When: system_prompt_sections_for する
    // Then: 連結結果は system_prompt_for と一致し、採用された appendix の preset 名を返す
    #[test]
    fn sections_join_to_system_prompt_and_name_the_chosen_appendix() {
        let catalog = complete_builder()
            .appendix_preset(Role::Worker, "worker-extra", "WORKER-APPENDIX")
            .category_appendix_preset(Role::Worker, "bug", "bug-extra", "BUG-APPENDIX")
            .build()
            .expect("完全なカタログは構築できるはずです");

        for (category, preset) in [(None, "worker-extra"), (Some("bug"), "bug-extra")] {
            let sections = catalog
                .system_prompt_sections_for(Role::Worker, category, "claude-opus-4-1")
                .expect("登録済みの部品のみを参照するはずです");
            let joined = sections
                .iter()
                .map(|section| section.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n");
            assert_eq!(
                joined,
                catalog
                    .system_prompt_for(Role::Worker, category, "claude-opus-4-1")
                    .unwrap()
            );
            let appendix = sections.last().expect("appendix が末尾のはずです");
            assert_eq!(appendix.kind, crate::prompt::PromptPartKind::Appendix);
            assert_eq!(appendix.preset.as_deref(), Some(preset));
            assert_eq!(sections[0].preset.as_deref(), Some("role-worker"));
            assert_eq!(sections[1].preset.as_deref(), Some("family-claude"));
        }
    }

    // Given: Reviewer × family-gpt の role×family 層を登録したカタログ
    // When: category なしの Reviewer を gpt-6.1-sol で system_prompt_sections_for する
    // Then: ModelFamily の直後に層が入り、登録した preset 名が由来として返る
    #[test]
    fn role_family_section_follows_model_family_for_plain_reviewer_on_gpt6() {
        let catalog = complete_builder()
            .role_family_section(
                Role::Reviewer,
                "family-gpt",
                "role-reviewer-gpt",
                "ROLE-FAMILY-MARK",
            )
            .build()
            .expect("完全なカタログは構築できるはずです");

        let sections = catalog
            .system_prompt_sections_for(Role::Reviewer, None, "gpt-6.1-sol")
            .expect("登録済みの部品のみを参照するはずです");

        let kinds: Vec<_> = sections.iter().map(|section| section.kind).collect();
        assert_eq!(
            kinds,
            [
                crate::prompt::PromptPartKind::RoleBaseline,
                crate::prompt::PromptPartKind::ModelFamily,
                crate::prompt::PromptPartKind::RoleFamily,
            ]
        );
        assert_eq!(sections[2].text, "ROLE-FAMILY-MARK");
        assert_eq!(sections[2].preset.as_deref(), Some("role-reviewer-gpt"));
    }

    // Given: Reviewer × family-gpt の role×family 層を登録したカタログ
    // When: 適用条件を外れる組み合わせ (category あり / 別ロール / 別 family) で解決する
    // Then: どれにも層は入らない (通常 Reviewer × GPT 系のみに付く)
    #[test]
    fn role_family_section_is_limited_to_plain_reviewer_of_the_registered_family() {
        let catalog = complete_builder()
            .role_family_section(
                Role::Reviewer,
                "family-gpt",
                "role-reviewer-gpt",
                "ROLE-FAMILY-MARK",
            )
            .build()
            .expect("完全なカタログは構築できるはずです");

        let cases = [
            (Role::Reviewer, Some("bug"), "gpt-5"),
            (Role::Worker, None, "gpt-5"),
            (Role::Reviewer, None, "claude-opus-4-1"),
            (Role::Reviewer, None, "gpt-4o"),
        ];
        for (role, category, model_id) in cases {
            let prompt = catalog
                .system_prompt_for(role, category, model_id)
                .expect("登録済みの部品のみを参照するはずです");
            assert!(
                !prompt.contains("ROLE-FAMILY-MARK"),
                "{} / {category:?} / {model_id} には付かないはずです",
                role.name()
            );
        }
    }

    // Given: Reviewer × family-gpt の層を登録したカタログ
    // When: モデルチェーンの構成を変えて system_prompt_sections_for_chain で解決する
    // Then: 実際に選択したメンバーが GPT のときだけ層が付く
    #[test]
    fn role_family_section_follows_the_selected_model() {
        let catalog = complete_builder()
            .role_family_section(
                Role::Reviewer,
                "family-gpt",
                "role-reviewer-gpt",
                "ROLE-FAMILY-MARK",
            )
            .build()
            .expect("完全なカタログは構築できるはずです");
        let cases: [(&str, &[&str], bool); 6] = [
            (
                "gpt-6.1-sol",
                &["gpt-6.1-sol", "gpt-5", "openai/gpt-10"],
                true,
            ),
            ("gpt-6.1-sol", &["gpt-6.1-sol", "claude-opus-4-1"], true),
            (
                "claude-opus-4-1",
                &["claude-opus-4-1", "gpt-6.1-sol"],
                false,
            ),
            ("gpt-6.1-sol", &["claude-opus-4-1", "gpt-6.1-sol"], true),
            ("claude-opus-4-1", &["claude-opus-4-1"], false),
            ("gpt-6.1-sol", &[], true),
        ];
        for (selected, chain, expected) in cases {
            let chain: Vec<String> = chain.iter().map(|id| (*id).to_owned()).collect();
            let sections = catalog
                .system_prompt_sections_for_chain(Role::Reviewer, None, selected, &chain)
                .expect("登録済みの部品のみを参照するはずです");
            assert_eq!(
                sections
                    .iter()
                    .any(|section| section.kind == crate::prompt::PromptPartKind::RoleFamily),
                expected,
                "selected = {selected}, chain = {chain:?}"
            );
        }
    }

    // Given: role×family 層を一切登録しない完全なカタログ
    // When: build し、Reviewer × gpt-5 を解決する
    // Then: 層は任意なので build は成功し、プロンプトに層は現れない
    #[test]
    fn role_family_section_is_optional_for_catalog_build() {
        let catalog = complete_builder()
            .build()
            .expect("role×family 層が未登録でも構築できるはずです");

        let sections = catalog
            .system_prompt_sections_for(Role::Reviewer, None, "gpt-5")
            .expect("登録済みの部品のみを参照するはずです");

        assert!(
            sections
                .iter()
                .all(|section| section.kind != crate::prompt::PromptPartKind::RoleFamily)
        );
    }

    // Given: ロールレベル appendix のみを持ち bug スコープは未登録のカタログ
    // When: Orchestrator / bug で system_prompt_for する
    // Then: ロールレベルの本文にフォールバックする
    #[test]
    fn system_prompt_for_falls_back_to_role_level_appendix_without_scoped_one() {
        let catalog = complete_builder()
            .build()
            .expect("完全なカタログは構築できるはずです");

        let prompt = catalog
            .system_prompt_for(Role::Orchestrator, Some("bug"), "claude-opus-4-1")
            .expect("登録済みの部品のみを参照するはずです");

        assert!(
            prompt.ends_with(&format!("ORCH-APPENDIX {SENTINEL}")),
            "スコープ未登録ならロールレベルの本文のはずです"
        );
    }

    // Given: Orchestrator/bug スコープ appendix を追加登録したカタログ
    // When: category None で system_prompt_for する
    // Then: ロールレベルの本文が採用され、スコープ登録の影響を受けない
    #[test]
    fn system_prompt_for_ignores_category_scoped_appendix_when_category_is_none() {
        let catalog = complete_builder()
            .category_appendix(
                Role::Orchestrator,
                "bug",
                format!("SCOPED-APPENDIX {SENTINEL}"),
            )
            .build()
            .expect("完全なカタログは構築できるはずです");

        let prompt = catalog
            .system_prompt_for(Role::Orchestrator, None, "claude-opus-4-1")
            .expect("登録済みの部品のみを参照するはずです");

        assert!(
            prompt.ends_with(&format!("ORCH-APPENDIX {SENTINEL}")),
            "category None ではロールレベルの本文のはずです"
        );
        assert!(
            !prompt.contains("SCOPED-APPENDIX"),
            "category None ではスコープの本文は現れないはずです"
        );
    }

    const WORKER_SUPPLEMENT: &str = "WORKER-DEEPSEEK-SUPPLEMENT";

    fn catalog_with_supplement() -> SystemPromptCatalog {
        complete_builder()
            .role_family_section(
                Role::Worker,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_SECTION,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET,
                WORKER_SUPPLEMENT,
            )
            .model_preset_sources(
                [
                    ("entry".into(), "Entry body".into()),
                    ("family".into(), "Family body".into()),
                ]
                .into(),
                ["entry".into()].into(),
            )
            .build()
            .expect("完全なカタログは構築できるはずです")
    }

    #[test]
    fn worker_deepseek_supplement_sits_once_after_the_family_for_every_category() {
        let catalog = catalog_with_supplement();
        for category in [None, Some("bug")] {
            for model in [
                "deepseek-v4.1-flash",
                "fireworks/DEEPSEEK-V4.1-FLASH",
                "accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast",
            ] {
                let sections = catalog
                    .system_prompt_sections_for(Role::Worker, category, model)
                    .unwrap();
                let kinds: Vec<_> = sections.iter().map(|section| section.kind).collect();
                let family = kinds
                    .iter()
                    .position(|kind| *kind == crate::prompt::PromptPartKind::ModelFamily)
                    .unwrap();
                assert_eq!(
                    kinds[family + 1],
                    crate::prompt::PromptPartKind::RoleFamily,
                    "{model} {category:?}"
                );
                assert_eq!(sections[family + 1].text, WORKER_SUPPLEMENT);
                assert_eq!(
                    sections[family + 1].preset.as_deref(),
                    Some(crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET)
                );
                let prompt = catalog
                    .system_prompt_for(Role::Worker, category, model)
                    .unwrap();
                assert_eq!(prompt.matches(WORKER_SUPPLEMENT).count(), 1, "{model}");
                assert!(prompt.contains(&format!("GENERIC-SECTION {SENTINEL}")));
                assert!(prompt.contains(&format!("WORKER-BASELINE {SENTINEL}")));
                if category.is_some() {
                    assert!(prompt.contains(&format!("BUG-OVERLAY {SENTINEL}")));
                }
            }
        }
    }

    #[test]
    fn worker_deepseek_supplement_is_limited_to_the_confirmed_worker_models() {
        let catalog = catalog_with_supplement();
        let skipped = [
            (Role::Reviewer, None, "deepseek-v4.1-flash"),
            (Role::Orchestrator, None, "deepseek-v4.1-flash"),
            (Role::Explorer, Some("bug"), "deepseek-v4.1-flash"),
            (Role::Worker, None, "deepseek-v4-flash"),
            (Role::Worker, None, "deepseek-v4.1-pro"),
            (Role::Worker, None, "deepseek"),
            (Role::Worker, None, "claude-opus-4-1"),
            (Role::Worker, None, "gpt-6.1-sol"),
            (Role::Worker, None, "deepseek-v4.1-flash-extra"),
        ];
        for (role, category, model) in skipped {
            let prompt = catalog.system_prompt_for(role, category, model).unwrap();
            assert!(
                !prompt.contains(WORKER_SUPPLEMENT),
                "{} / {category:?} / {model}",
                role.name()
            );
        }
    }

    #[test]
    fn worker_deepseek_supplement_yields_to_the_common_appendix_with_the_same_name() {
        let catalog = complete_builder()
            .role_family_section(
                Role::Worker,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_SECTION,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET,
                WORKER_SUPPLEMENT,
            )
            .appendix_preset(
                Role::Worker,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET,
                "COMMON-APPENDIX-BODY",
            )
            .build()
            .unwrap();
        let sections = catalog
            .system_prompt_sections_for(Role::Worker, None, "deepseek-v4.1-flash")
            .unwrap();
        assert!(
            sections
                .iter()
                .all(|section| section.kind != crate::prompt::PromptPartKind::RoleFamily)
        );
        let prompt = catalog
            .system_prompt_for(Role::Worker, None, "deepseek-v4.1-flash")
            .unwrap();
        assert_eq!(prompt.matches("COMMON-APPENDIX-BODY").count(), 1);
        assert!(!prompt.contains(WORKER_SUPPLEMENT));
        let other = catalog
            .system_prompt_for(Role::Worker, None, "claude-opus-4-1")
            .unwrap();
        assert_eq!(other.matches("COMMON-APPENDIX-BODY").count(), 1);
    }

    fn worker_selection(
        catalog: &SystemPromptCatalog,
        binding: config::types::agents::ResolvedAgentBinding,
        target: &str,
        chain: &[(&str, usize)],
    ) -> (
        crate::InitialPromptSelection,
        crate::prompt::model_preset::Table,
    ) {
        let make = |entry, name: &str, model: &str| routing::ChainMember {
            entry,
            route: name.into(),
            target: routing::ResolvedRoute {
                profile: "profile".into(),
                model_id: model.into(),
                attributes: Default::default(),
            },
            reasoning_effort: None,
        };
        let members: Vec<_> = chain
            .iter()
            .map(|(model, entry)| make(*entry, "main", model))
            .collect();
        let member = members
            .iter()
            .find(|member| member.target.model_id == target)
            .cloned();
        let target_route = members
            .iter()
            .find(|member| member.target.model_id == target)
            .map(|member| member.target.clone())
            .unwrap_or_else(|| routing::ResolvedRoute {
                profile: "profile".into(),
                model_id: target.into(),
                attributes: Default::default(),
            });
        let selected = crate::InitialPromptSelection {
            target: target_route,
            member,
            members,
            binding,
        };
        let table = catalog
            .freeze_model_presets(Role::Worker, None, &selected)
            .unwrap();
        (selected, table)
    }

    #[test]
    fn frozen_worker_default_follows_the_effective_target_and_keeps_explicit_precedence() {
        use crate::prompt::model_preset::ModelPresetSource;
        let catalog = catalog_with_supplement();
        let cfg = config::Config::load_standalone_text(
            r#"
            [agents.worker]
            models = [{route = "main", preset = "entry"}, {route = "backup"}]
            "#,
        )
        .unwrap();
        let binding = cfg.agents.binding_for("worker", None).unwrap();
        let chain = [
            ("deepseek-v4.1-flash", 0),
            ("claude-opus-4-6", 1),
            ("deepseek-v4p1-flash-1214-ultrafast", 1),
        ];
        let (selected, table) =
            worker_selection(&catalog, binding.clone(), "deepseek-v4.1-flash", &chain);
        let default = table.model_default.as_ref().unwrap();
        assert_eq!(default.family, "generic");
        let preset = default.preset.as_ref().unwrap();
        assert_eq!(
            preset.name,
            crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET
        );
        assert_eq!(preset.source, ModelPresetSource::Default);
        assert_eq!(table.bodies[&preset.name].text, WORKER_SUPPLEMENT);
        assert_eq!(table.initial(&selected).preset.unwrap().name, "entry");
        let backup = selected
            .members
            .iter()
            .find(|member| member.target.model_id == "deepseek-v4p1-flash-1214-ultrafast")
            .unwrap()
            .target
            .member_key();
        let frozen_choice = table.for_target(&backup, true);
        assert_eq!(
            frozen_choice.preset.as_ref().unwrap().name,
            crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET
        );
        let backup_entry = selected
            .members
            .iter()
            .find(|member| member.target.model_id == "claude-opus-4-6")
            .unwrap()
            .target
            .member_key();
        assert!(table.for_target(&backup_entry, true).preset.is_none());

        // Target on a non-confirmed model with the confirmed one later in the chain.
        let selection = crate::InitialPromptSelection {
            target: selected
                .members
                .iter()
                .find(|member| member.target.model_id == "claude-opus-4-6")
                .unwrap()
                .target
                .clone(),
            member: selected
                .members
                .iter()
                .find(|member| member.target.model_id == "claude-opus-4-6")
                .cloned(),
            members: selected.members.clone(),
            binding: selected.binding.clone(),
        };
        let frozen = catalog
            .freeze_model_presets(Role::Worker, None, &selection)
            .unwrap();
        assert!(frozen.model_default.is_some());
        assert!(frozen.initial(&selection).preset.is_none());

        // No candidate can use the default: nothing is frozen.
        let plain = [("claude-opus-4-6", 1)];
        let (_, table) = worker_selection(&catalog, binding.clone(), "claude-opus-4-6", &plain);
        assert!(table.model_default.is_none());

        // A family preset takes precedence over the built-in default.
        let cfg = config::Config::load_standalone_text(
            r#"
            [agents.worker]
            models = [{route = "main"}]
            family_presets = { generic = "family" }
            "#,
        )
        .unwrap();
        let binding = cfg.agents.binding_for("worker", None).unwrap();
        let (_, table) = worker_selection(
            &catalog,
            binding,
            "deepseek-v4.1-flash",
            &[("deepseek-v4.1-flash", 0)],
        );
        assert!(table.model_default.is_none());
        assert_eq!(
            table.families["generic"].preset.as_ref().unwrap().name,
            "family"
        );
    }

    #[test]
    fn frozen_worker_default_yields_to_the_common_appendix_with_the_same_name() {
        let catalog = complete_builder()
            .role_family_section(
                Role::Worker,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_SECTION,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET,
                WORKER_SUPPLEMENT,
            )
            .appendix_preset(
                Role::Worker,
                crate::prompt::family::WORKER_DEEPSEEK_V41_FLASH_PRESET,
                "COMMON-APPENDIX-BODY",
            )
            .build()
            .unwrap();
        let cfg = config::Config::load_standalone_text(
            r#"
            [agents.worker]
            models = [{route = "main"}]
            "#,
        )
        .unwrap();
        let binding = cfg.agents.binding_for("worker", None).unwrap();
        let (_, table) = worker_selection(
            &catalog,
            binding,
            "deepseek-v4.1-flash",
            &[("deepseek-v4.1-flash", 0)],
        );
        assert!(table.model_default.is_none());
    }
}
