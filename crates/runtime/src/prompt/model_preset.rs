//! Run-owned snapshot of just the two System sections allowed to change at fallback.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use providers::{ContentBlock, Message, Role};
use routing::{ChainMember, MemberKey, ResolvedRoute};
use serde::{Deserialize, Serialize};

use super::classify;
use super::family::is_deepseek_v41_flash;

const MAX_BYTES: usize = 131_072;

#[doc(hidden)]
pub struct InitialPromptSelection {
    pub(crate) target: ResolvedRoute,
    pub(crate) member: Option<ChainMember>,
    pub(crate) members: Vec<ChainMember>,
    pub(crate) binding: config::ResolvedAgentBinding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelPresetSource {
    Entry,
    Family,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PresetRef {
    pub(crate) name: String,
    pub(crate) source: ModelPresetSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    pub(crate) family: String,
    pub(crate) preset: Option<PresetRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenBody {
    pub(crate) text: String,
    pub(crate) user_override: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Table {
    pub(crate) bodies: BTreeMap<String, FrozenBody>,
    pub(crate) families: BTreeMap<String, Selection>,
    pub(crate) members: Vec<(MemberKey, Selection)>,
    /// The Worker model supplement selected at run start for the confirmed
    /// DeepSeek IDs. Absent in snapshots written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model_default: Option<Selection>,
}

impl Table {
    pub(crate) fn for_target(&self, key: &MemberKey, chain: bool) -> &Selection {
        let selection = if chain
            && let Ok(index) = self.members.binary_search_by(|(member, _)| member.cmp(key))
        {
            &self.members[index].1
        } else {
            &self.families[classify(&key.model).config_key()]
        };
        if selection.preset.is_none()
            && is_deepseek_v41_flash(&key.model)
            && let Some(default) = &self.model_default
        {
            return default;
        }
        selection
    }

    pub(crate) fn initial(&self, selected: &InitialPromptSelection) -> Selection {
        let mut choice = self
            .for_target(&selected.target.member_key(), false)
            .clone();
        if let Some(preset) = selected
            .member
            .as_ref()
            .and_then(|m| selected.binding.models[m.entry].preset.as_ref())
        {
            choice.preset = Some(PresetRef {
                name: preset.clone(),
                source: ModelPresetSource::Entry,
            });
        }
        choice
    }

    fn slot(&self, selection: &Selection) -> String {
        let family = &self.bodies[&format!("family-{}", selection.family)].text;
        let preset = selection
            .preset
            .as_ref()
            .map(|reference| &self.bodies[&reference.name].text);
        [Some(family), preset]
            .into_iter()
            .flatten()
            .filter(|body| !body.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn validate(&self) -> Result<(), &'static str> {
        let families = super::catalog::ALL_FAMILIES.map(|family| family.config_key());
        let valid = |section: &Selection| {
            self.bodies
                .contains_key(&format!("family-{}", section.family))
                && section
                    .preset
                    .as_ref()
                    .is_none_or(|preset| self.bodies.contains_key(&preset.name))
        };
        if self.families.len() != families.len()
            || families.iter().any(|key| {
                self.families.get(*key).is_none_or(|s| {
                    s.family != *key
                        || !valid(s)
                        || s.preset
                            .as_ref()
                            .is_some_and(|p| p.source == ModelPresetSource::Entry)
                })
            })
            || self.members.windows(2).any(|pair| pair[0].0 >= pair[1].0)
            || self.members.iter().any(|(key, s)| {
                let family = classify(&key.model).config_key();
                s.family != family
                    || !valid(s)
                    || (s
                        .preset
                        .as_ref()
                        .is_none_or(|p| p.source != ModelPresetSource::Entry)
                        && s != &self.families[family])
            })
            || self.model_default.as_ref().is_some_and(|s| {
                s.family != "generic"
                    || !valid(s)
                    || s.preset.as_ref().is_none_or(|p| {
                        p.source != ModelPresetSource::Default
                            || p.name != super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET
                    })
            })
        {
            return Err("invalid frozen model preset table");
        }
        let names = self
            .families
            .values()
            .chain(self.members.iter().map(|(_, selection)| selection))
            .chain(self.model_default.iter())
            .flat_map(|s| {
                std::iter::once(format!("family-{}", s.family))
                    .chain(s.preset.iter().map(|p| p.name.clone()))
            })
            .collect::<BTreeSet<_>>();
        if !names.iter().eq(self.bodies.keys()) {
            return Err("invalid frozen model preset body references");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenModelSystem {
    #[serde(
        serialize_with = "serialize_table",
        deserialize_with = "deserialize_table"
    )]
    table: Arc<Table>,
    applied: MemberKey,
    applied_chain: bool,
    e1_destination: Option<MemberKey>,
    // A prepared candidate can be saved before any request used its System.
    pending_wire: bool,
    // The slice owns its surrounding separator when nonempty. The empty
    // slice is its insertion point; the separator between fixed parts remains.
    start: usize,
    end: usize,
    prefix: bool,
    suffix: bool,
}

pub(crate) fn deserialize_present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<FrozenModelSystem>, D::Error> {
    FrozenModelSystem::deserialize(deserializer).map(Some)
}

fn serialize_table<S: serde::Serializer>(table: &Table, serializer: S) -> Result<S::Ok, S::Error> {
    table.serialize(serializer)
}

fn deserialize_table<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Arc<Table>, D::Error> {
    Table::deserialize(deserializer).map(Arc::new)
}

impl FrozenModelSystem {
    pub(crate) fn assemble(
        table: Table,
        selected: &InitialPromptSelection,
        prefix: &str,
        suffix: &str,
    ) -> Result<(Self, String), &'static str> {
        let mut result = Self {
            table: Arc::new(table),
            applied: selected.target.member_key(),
            applied_chain: selected.member.is_some(),
            e1_destination: None,
            pending_wire: false,
            start: prefix.len(),
            end: prefix.len(),
            prefix: !prefix.is_empty(),
            suffix: !suffix.is_empty(),
        };
        let slot = result.slot();
        result.end += slot.len();
        result.validate_snapshot()?;
        let gap = if result.prefix && result.suffix {
            "\n\n"
        } else {
            ""
        };
        Ok((result, format!("{prefix}{slot}{gap}{suffix}")))
    }

    fn slot(&self) -> String {
        let text = self
            .table
            .slot(self.table.for_target(&self.applied, self.applied_chain));
        if text.is_empty() {
            text
        } else if self.prefix {
            format!("\n\n{text}")
        } else if self.suffix {
            format!("{text}\n\n")
        } else {
            text
        }
    }

    fn validate_snapshot(&self) -> Result<(), &'static str> {
        let json =
            serde_json::to_string(self).map_err(|_| "cannot serialize frozen model presets")?;
        if json.len() > MAX_BYTES {
            return Err("frozen model presets exceed 131,072 bytes");
        }
        // This descriptor bypasses history redaction. Check the exact JSON as
        // well as unescaped text, including bodies that may never be sent.
        let redactor = secret_guard::SecretRedactor::from_env();
        if redactor.detect(&json).is_some()
            || self
                .table
                .bodies
                .values()
                .any(|body| redactor.detect(&body.text).is_some())
        {
            return Err("frozen model presets contain secret material");
        }
        Ok(())
    }

    pub(crate) fn validate(&self, messages: &[Message]) -> Result<(), &'static str> {
        self.validate_snapshot()?;
        self.table.validate()?;
        if self.pending_wire && (!self.applied_chain || self.e1_destination.is_some()) {
            return Err("invalid frozen model preset transition");
        }
        let text = system_text(messages)?;
        if self.prefix != (self.start > 0)
            || self.suffix != (self.end < text.len())
            || text.get(self.start..self.end) != Some(self.slot().as_str())
            || (self.prefix
                && self.suffix
                && !text
                    .get(self.end..)
                    .is_some_and(|suffix| suffix.starts_with("\n\n")))
        {
            return Err("invalid frozen model preset System range");
        }
        Ok(())
    }

    pub(crate) fn destination(&self) -> MemberKey {
        self.e1_destination
            .as_ref()
            .unwrap_or(&self.applied)
            .clone()
    }

    pub(crate) fn accept_e1(&mut self, destination: MemberKey) -> Result<(), &'static str> {
        self.e1_destination = Some(destination);
        self.pending_wire = false;
        self.validate_snapshot()
    }

    pub(crate) fn prepared_member(&self) -> Option<MemberKey> {
        self.pending_wire.then(|| self.applied.clone())
    }

    pub(crate) fn observe_wire(&mut self, target: &MemberKey) {
        if self.applied == *target {
            self.pending_wire = false;
        }
    }

    pub(crate) fn fork(&mut self) {
        self.e1_destination = None;
        self.pending_wire = false;
    }

    pub(crate) fn apply(
        &mut self,
        messages: &mut [Message],
        target: MemberKey,
    ) -> Result<(), &'static str> {
        let old = self.slot();
        self.applied = target;
        self.applied_chain = true;
        self.e1_destination = None;
        self.pending_wire = true;
        let new = self.slot();
        if old != new {
            let text = system_text_mut(messages)?;
            if text.get(self.start..self.end) != Some(old.as_str()) {
                return Err("invalid frozen model preset System range");
            }
            text.replace_range(self.start..self.end, &new);
            self.end = self.start + new.len();
        }
        self.validate_snapshot()
    }
}

fn system_text(messages: &[Message]) -> Result<&String, &'static str> {
    let Some(Message {
        role: Role::System,
        content,
    }) = messages.first()
    else {
        return Err("missing frozen model preset System message");
    };
    match content.first() {
        Some(ContentBlock::Text { text }) => Ok(text),
        _ => Err("missing frozen model preset System text"),
    }
}

fn system_text_mut(messages: &mut [Message]) -> Result<&mut String, &'static str> {
    let Some(Message {
        role: Role::System,
        content,
    }) = messages.first_mut()
    else {
        return Err("missing frozen model preset System message");
    };
    match content.first_mut() {
        Some(ContentBlock::Text { text }) => Ok(text),
        _ => Err("missing frozen model preset System text"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(initial: ResolvedRoute) -> InitialPromptSelection {
        InitialPromptSelection {
            target: initial,
            member: None,
            members: vec![],
            binding: config::AgentsConfig::default()
                .binding_for("reviewer", None)
                .unwrap(),
        }
    }

    fn route(model_id: &str) -> ResolvedRoute {
        ResolvedRoute {
            profile: "profile".into(),
            model_id: model_id.into(),
            attributes: Default::default(),
        }
    }

    fn table(gpt: String) -> Table {
        let mut bodies = BTreeMap::new();
        let mut families = BTreeMap::new();
        for family in super::super::catalog::ALL_FAMILIES {
            bodies.insert(
                family.base_section_key().into(),
                FrozenBody {
                    text: if family.config_key() == "gpt" {
                        gpt.clone()
                    } else {
                        String::new()
                    },
                    user_override: false,
                },
            );
            let key = family.config_key().to_owned();
            families.insert(
                key.clone(),
                Selection {
                    family: key,
                    preset: None,
                },
            );
        }
        Table {
            bodies,
            families,
            members: vec![],
            model_default: None,
        }
    }

    fn supplement() -> Selection {
        Selection {
            family: "generic".to_owned(),
            preset: Some(PresetRef {
                name: super::super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET.to_owned(),
                source: ModelPresetSource::Default,
            }),
        }
    }

    fn table_with_default(gpt: String, supplement_body: String) -> Table {
        let mut table = table(gpt);
        table.model_default = Some(supplement());
        table.bodies.insert(
            super::super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET.to_owned(),
            FrozenBody {
                text: supplement_body,
                user_override: false,
            },
        );
        table
    }

    fn deepseek() -> MemberKey {
        route("accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast").member_key()
    }

    fn message(text: String) -> Message {
        Message {
            role: Role::System,
            content: vec![ContentBlock::Text { text }],
        }
    }

    #[test]
    fn restores_the_same_bytes_after_an_empty_nonempty_empty_round_trip() {
        let source = selection(route("claude-opus-4-6"));
        for (prefix, suffix) in [
            ("日本語", "fixed GPT text"),
            ("", "fixed GPT text"),
            ("日本語", ""),
            ("", ""),
        ] {
            let (frozen, initial) =
                FrozenModelSystem::assemble(table("GPT text".into()), &source, prefix, suffix)
                    .unwrap();
            let mut messages = vec![message(initial.clone())];
            let encoded = serde_json::to_vec(&frozen).unwrap();
            let mut restored: FrozenModelSystem = serde_json::from_slice(&encoded).unwrap();
            restored.validate(&messages).unwrap();
            restored
                .apply(&mut messages, route("gpt-6.2-sol+fast").member_key())
                .unwrap();
            let expected = [prefix, "GPT text", suffix]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n");
            assert_eq!(system_text(&messages).unwrap(), &expected);
            restored.validate(&messages).unwrap();
            restored
                .apply(&mut messages, source.target.member_key())
                .unwrap();
            assert_eq!(
                system_text(&messages).unwrap().as_bytes(),
                initial.as_bytes()
            );
        }
    }

    #[test]
    fn rejects_preexisting_secret_bearing_snapshot_even_if_current_system_has_no_secret() {
        let source = selection(route("claude-opus-4-6"));
        let (frozen, text) =
            FrozenModelSystem::assemble(table("safe reserve".into()), &source, "role", "").unwrap();
        let mut json = serde_json::to_value(frozen).unwrap();
        json["table"]["bodies"]["family-gpt"]["text"] =
            ["sk", "-", &"a".repeat(48)].concat().into();
        let restored: FrozenModelSystem = serde_json::from_value(json).unwrap();
        assert_eq!(
            restored.validate(&[message(text)]),
            Err("frozen model presets contain secret material")
        );
    }

    #[test]
    fn rejects_oversized_or_misaligned_saved_selection_without_emitting_body() {
        let source = selection(route("gpt-6"));
        let mut too_large = table("x".repeat(65_536));
        too_large.bodies.get_mut("family-claude").unwrap().text = "y".repeat(65_536);
        assert_eq!(
            FrozenModelSystem::assemble(too_large, &source, "role", "").unwrap_err(),
            "frozen model presets exceed 131,072 bytes"
        );

        let (mut frozen, text) =
            FrozenModelSystem::assemble(table("GPT text".into()), &source, "日本語", "fixed")
                .unwrap();
        let messages = [message(text)];
        frozen.start -= 1; // Middle of an encoded character.
        assert!(frozen.validate(&messages).is_err());
    }

    // A restore snapshot written before the attributes existed holds every member as the
    // two-element `[profile, model]`. A build update must not turn those members into
    // something else: it reads them as standard/off, and the same System text is applied.
    #[test]
    fn a_snapshot_with_two_element_member_keys_reads_as_standard_off_and_applies_the_same_text() {
        let source = selection(route("claude-opus-4-6"));
        let mut table = table("GPT text".into());
        table.members = vec![(
            route("gpt-6.2-sol").member_key(),
            Selection {
                family: "gpt".into(),
                preset: None,
            },
        )];
        let (frozen, initial) =
            FrozenModelSystem::assemble(table, &source, "role", "fixed").unwrap();
        let mut legacy = serde_json::to_value(&frozen).unwrap();
        legacy["applied"] = serde_json::json!(["profile", "claude-opus-4-6"]);
        legacy["table"]["members"][0][0] = serde_json::json!(["profile", "gpt-6.2-sol"]);
        let restored: FrozenModelSystem = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored, frozen);
        let mut messages = vec![message(initial)];
        restored.validate(&messages).unwrap();
        let mut restored = restored;
        restored
            .apply(&mut messages, route("gpt-6.2-sol").member_key())
            .unwrap();
        assert!(system_text(&messages).unwrap().contains("GPT text"));
        let encoded = serde_json::to_value(&restored).unwrap();
        assert_eq!(
            encoded["applied"],
            serde_json::json!({"profile": "profile", "model": "gpt-6.2-sol"}),
            "a rewritten snapshot uses the current form"
        );
    }

    #[test]
    fn model_default_is_used_only_without_a_selected_preset_for_the_confirmed_model() {
        let table = table_with_default("GPT text".into(), "DeepSeek supplement".into());
        let default = supplement();
        assert_eq!(table.for_target(&deepseek(), false), &default);
        assert_eq!(table.for_target(&deepseek(), true), &default);
        assert_eq!(
            table.for_target(&route("deepseek-v4.1-flash").member_key(), false),
            &default
        );
        assert_eq!(
            table.for_target(&route("claude-opus-4-6").member_key(), false),
            &table.families["claude"]
        );
        assert_eq!(
            table.for_target(&route("deepseek-v4-flash").member_key(), false),
            &table.families["generic"]
        );

        let mut with_member = table.clone();
        with_member.members = vec![(
            deepseek(),
            Selection {
                family: "generic".into(),
                preset: None,
            },
        )];
        assert_eq!(with_member.for_target(&deepseek(), true), &default);

        let mut entry = table.clone();
        entry.members = vec![(
            deepseek(),
            Selection {
                family: "generic".into(),
                preset: Some(PresetRef {
                    name: "entry".into(),
                    source: ModelPresetSource::Entry,
                }),
            },
        )];
        entry.bodies.insert(
            "entry".into(),
            FrozenBody {
                text: "Entry body".into(),
                user_override: false,
            },
        );
        assert_eq!(
            entry
                .for_target(&deepseek(), true)
                .preset
                .as_ref()
                .unwrap()
                .name,
            "entry"
        );

        let mut family = table.clone();
        family.families.get_mut("generic").unwrap().preset = Some(PresetRef {
            name: "family".into(),
            source: ModelPresetSource::Family,
        });
        family.bodies.insert(
            "family".into(),
            FrozenBody {
                text: "Family body".into(),
                user_override: false,
            },
        );
        assert_eq!(
            family
                .for_target(&deepseek(), false)
                .preset
                .as_ref()
                .unwrap()
                .name,
            "family"
        );
    }

    #[test]
    fn slot_and_apply_switch_the_model_default_at_the_chain_boundary() {
        let source = selection(route("claude-opus-4-6"));
        let (frozen, initial) = FrozenModelSystem::assemble(
            table_with_default(String::new(), "DeepSeek supplement".into()),
            &source,
            "role",
            "fixed",
        )
        .unwrap();
        assert_eq!(initial, "role\n\nfixed");
        let mut messages = vec![message(initial.clone())];
        let encoded = serde_json::to_vec(&frozen).unwrap();
        assert!(
            String::from_utf8(encoded)
                .unwrap()
                .contains("model_default"),
            "the frozen default is saved"
        );
        let mut restored: FrozenModelSystem =
            serde_json::from_slice(&serde_json::to_vec(&frozen).unwrap()).unwrap();
        restored.validate(&messages).unwrap();
        restored.apply(&mut messages, deepseek()).unwrap();
        assert_eq!(
            system_text(&messages).unwrap(),
            "role\n\nDeepSeek supplement\n\nfixed"
        );
        restored.validate(&messages).unwrap();
        restored
            .apply(&mut messages, source.target.member_key())
            .unwrap();
        assert_eq!(system_text(&messages).unwrap(), &initial);
        restored.validate(&messages).unwrap();
    }

    #[test]
    fn snapshot_without_model_default_reads_as_none_and_round_trips() {
        let source = selection(route("claude-opus-4-6"));
        let (frozen, _) =
            FrozenModelSystem::assemble(table("GPT text".into()), &source, "role", "").unwrap();
        let encoded = serde_json::to_value(&frozen).unwrap();
        assert!(encoded["table"].get("model_default").is_none());
        let mut legacy = encoded.clone();
        legacy["table"]
            .as_object_mut()
            .unwrap()
            .remove("model_default");
        let restored: FrozenModelSystem = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored, frozen);

        let (with_default, _) = FrozenModelSystem::assemble(
            table_with_default("GPT text".into(), "DeepSeek supplement".into()),
            &source,
            "role",
            "",
        )
        .unwrap();
        let encoded = serde_json::to_vec(&with_default).unwrap();
        let restored: FrozenModelSystem = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(restored, with_default);
    }

    #[test]
    fn validate_rejects_an_invalid_model_default_selection_or_body_set() {
        let valid = table_with_default("GPT text".into(), "DeepSeek supplement".into());
        valid.validate().unwrap();

        for broken in [
            Selection {
                family: "gpt".into(),
                ..supplement()
            },
            Selection {
                family: "generic".into(),
                preset: None,
            },
            Selection {
                family: "generic".into(),
                preset: Some(PresetRef {
                    name: super::super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET.into(),
                    source: ModelPresetSource::Family,
                }),
            },
            Selection {
                family: "generic".into(),
                preset: Some(PresetRef {
                    name: super::super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET.into(),
                    source: ModelPresetSource::Entry,
                }),
            },
            Selection {
                family: "generic".into(),
                preset: Some(PresetRef {
                    name: "other-preset".into(),
                    source: ModelPresetSource::Default,
                }),
            },
        ] {
            let mut table = valid.clone();
            table.model_default = Some(broken.clone());
            assert_eq!(
                table.validate(),
                Err("invalid frozen model preset table"),
                "{broken:?}"
            );
        }

        let mut missing = valid.clone();
        missing
            .bodies
            .remove(super::super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET);
        assert_eq!(missing.validate(), Err("invalid frozen model preset table"));

        let mut extra = valid.clone();
        extra.bodies.insert(
            "orphan".into(),
            FrozenBody {
                text: "Orphan".into(),
                user_override: false,
            },
        );
        assert_eq!(
            extra.validate(),
            Err("invalid frozen model preset body references")
        );

        let mut oversized = valid.clone();
        oversized
            .bodies
            .get_mut(super::super::family::WORKER_DEEPSEEK_V41_FLASH_PRESET)
            .unwrap()
            .text = "x".repeat(MAX_BYTES);
        let source = selection(route("claude-opus-4-6"));
        assert_eq!(
            FrozenModelSystem::assemble(oversized, &source, "role", "").unwrap_err(),
            "frozen model presets exceed 131,072 bytes"
        );

        let secret = ["sk", "-", &"a".repeat(48)].concat();
        assert_eq!(
            FrozenModelSystem::assemble(
                table_with_default("GPT text".into(), secret),
                &source,
                "role",
                ""
            )
            .unwrap_err(),
            "frozen model presets contain secret material"
        );
    }
}
