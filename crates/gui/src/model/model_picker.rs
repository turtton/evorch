use std::collections::BTreeMap;

use workbench_protocol::commands::ModelPreference;
use workbench_protocol::model_attributes::{AttributeReach, DaybreakAccess, ModelSpeed};
use workbench_protocol::namespaces::settings::{ModelCapabilities, ProviderKind};

use super::effort::DEFAULT_EFFORT_LEVELS;
use super::model_attributes::{AttributeOptions, Offer, attributes_label};

/// Credential-free provider metadata the picker lists, from the core's model choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileSummary {
    pub name: String,
    pub provider_type: ProviderKind,
    pub models: Vec<String>,
    pub default_model: Option<String>,
    /// Configured effort choices by model ID; absent models use the common defaults.
    pub effort_levels: BTreeMap<String, Vec<String>>,
    /// What the profile's adapter can carry, as the core judges it.
    pub attributes: AttributeReach,
    /// What the provider's model list says of each model, by ID: empty until it was read.
    /// Its display names are labels only; a selection names the model by its ID.
    pub details: BTreeMap<String, ModelCapabilities>,
}

/// Which step of the picker modal is showing.
#[derive(Debug, Default, Clone, PartialEq)]
pub enum PickerStage {
    /// Searching the provider/model list.
    #[default]
    Models,
    /// The options of the model just picked, edited as a draft: nothing is chosen until Apply.
    Options {
        draft: ModelPreference,
        /// The selection the step opened with; a value it holds stays choosable even when the
        /// model does not offer it, so going through the options never drops it.
        initial: ModelPreference,
        /// What was already chosen for this very model (profile and model), if it was: its
        /// values are applied as they are, even unconfirmed. Values the step opened with that
        /// came from another model are not, and are judged on Apply like a new choice.
        saved: Option<Box<ModelPreference>>,
        /// The option row the arrow keys change, as an index into [`OptionChoices::axes`].
        focus: usize,
    },
}

/// One row of the options step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptionAxis {
    Effort,
    Speed,
    Daybreak,
}

/// What each option row of a model offers. A row with one choice has nothing to choose and is
/// not shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OptionChoices {
    /// `None` is the default effort.
    pub efforts: Vec<Option<String>>,
    /// The speeds that may be chosen, and the saved one with its offer (`None`: the adapter
    /// cannot carry it) when it is not offered.
    pub speeds: Vec<(ModelSpeed, Option<Offer>)>,
    pub daybreaks: Vec<(DaybreakAccess, Option<Offer>)>,
}

impl OptionChoices {
    pub fn axes(&self) -> Vec<OptionAxis> {
        [
            (OptionAxis::Effort, self.efforts.len()),
            (OptionAxis::Speed, self.speeds.len()),
            (OptionAxis::Daybreak, self.daybreaks.len()),
        ]
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|(axis, _)| axis)
        .collect()
    }
}

/// State of the model picker modal, shared by every composer.
#[derive(Debug, Default)]
pub struct ModelPickerState {
    pub open: bool,
    pub query: String,
    /// Highlighted row of the filtered model list.
    pub selected: usize,
    pub stage: PickerStage,
    /// The search box takes focus on the next frame, right after opening.
    pub focus_query: bool,
    /// The last Apply found a value chosen in the draft no longer offered (the model list
    /// changed while the picker was open): it was put back and nothing was chosen.
    pub refused: bool,
}

impl ModelPickerState {
    /// Opens the modal on the model list with the current model highlighted.
    pub fn open(&mut self, current: Option<&ModelPreference>, profiles: &[ProfileSummary]) {
        self.open = true;
        self.query.clear();
        self.stage = PickerStage::Models;
        self.refused = false;
        self.focus_query = true;
        self.selected = picker_rows(profiles, "")
            .iter()
            .position(|row| match (row, current) {
                (PickerRow::Automatic, None) => true,
                (PickerRow::Model(option), Some(current)) => {
                    same_model(&option.preference, current)
                }
                _ => false,
            })
            .unwrap_or(0);
    }

    pub fn close(&mut self) {
        self.open = false;
        self.stage = PickerStage::Models;
    }

    /// Back or Esc in the options step: the model list again, with nothing chosen.
    pub fn back(&mut self) {
        self.stage = PickerStage::Models;
        self.refused = false;
        self.focus_query = true;
    }

    /// Applies a row of the model list. Returns the new selection once it is final; a model
    /// with options to choose moves to the options step instead.
    pub fn choose_row(
        &mut self,
        row: &PickerRow,
        current: Option<&ModelPreference>,
        profiles: &[ProfileSummary],
        suggest_effort: bool,
    ) -> Option<Option<ModelPreference>> {
        match row {
            PickerRow::Automatic => {
                self.close();
                Some(None)
            }
            PickerRow::Model(option) => {
                let mut model = switch_model(current, option.preference.clone(), profiles);
                if suggest_effort
                    && model.reasoning_effort.is_none()
                    && current.is_none_or(|current| {
                        !same_model(current, &model)
                            // A model with no choices gave the user no chance to pick Default.
                            && (current.reasoning_effort.is_some()
                                || effort_choices(current, profiles).is_empty())
                    })
                {
                    model.reasoning_effort =
                        middle_effort(&effort_choices(&model, profiles)).cloned();
                }
                if option_choices(&model, profiles).axes().is_empty() {
                    self.close();
                    return Some(Some(model));
                }
                self.stage = PickerStage::Options {
                    draft: model.clone(),
                    initial: model,
                    saved: current
                        .filter(|current| same_model(current, &option.preference))
                        .cloned()
                        .map(Box::new),
                    focus: 0,
                };
                self.refused = false;
                None
            }
        }
    }

    /// Apply or Enter in the options step: the draft is the selection, once each of its values
    /// that was not already chosen for this model is offered by `profiles` now (or is `None`).
    /// A value that is not (the model list changed while the picker was open) is put back to
    /// what this model had (or the default), nothing is chosen and [`Self::refused`] asks to
    /// choose again. A value already chosen for this model (saved, perhaps unconfirmed) is not
    /// judged.
    pub fn apply(&mut self, profiles: &[ProfileSummary]) -> Option<Option<ModelPreference>> {
        let PickerStage::Options {
            draft,
            initial,
            saved,
            ..
        } = &mut self.stage
        else {
            return None;
        };
        let efforts = effort_choices(initial, profiles);
        let effort_is_offered = draft
            .reasoning_effort
            .as_ref()
            .is_none_or(|effort| efforts.contains(effort));
        let options = attribute_options(initial, profiles);
        let saved = saved.as_deref();
        let mut stale = false;
        if saved.map(|saved| &saved.reasoning_effort) != Some(&draft.reasoning_effort)
            && !effort_is_offered
        {
            draft.reasoning_effort = saved.and_then(|saved| saved.reasoning_effort.clone());
            stale = true;
        }
        if saved.map(|saved| saved.speed) != Some(draft.speed) && !options.speed.offers(draft.speed)
        {
            draft.speed = saved.map(|saved| saved.speed).unwrap_or_default();
            stale = true;
        }
        if saved.map(|saved| saved.daybreak) != Some(draft.daybreak)
            && !options.daybreak.offers(draft.daybreak)
        {
            draft.daybreak = saved.map(|saved| saved.daybreak).unwrap_or_default();
            stale = true;
        }
        self.refused = stale;
        if stale {
            return None;
        }
        let chosen = draft.clone();
        self.close();
        Some(Some(chosen))
    }

    /// The draft of the options step.
    pub fn draft_mut(&mut self) -> Option<&mut ModelPreference> {
        match &mut self.stage {
            PickerStage::Options { draft, .. } => Some(draft),
            PickerStage::Models => None,
        }
    }

    /// Moves the focused option row (`down`: to the next).
    pub fn move_focus(&mut self, profiles: &[ProfileSummary], down: bool) {
        let PickerStage::Options { initial, focus, .. } = &mut self.stage else {
            return;
        };
        let rows = option_choices(initial, profiles).axes().len();
        if rows == 0 {
            return;
        }
        *focus = if down {
            (*focus + 1) % rows
        } else {
            (*focus + rows - 1) % rows
        };
    }

    /// Moves the value of the focused option row by one (`forward`: to the next), stopping at
    /// either end.
    pub fn step_value(&mut self, profiles: &[ProfileSummary], forward: bool) {
        let PickerStage::Options {
            draft,
            initial,
            focus,
            ..
        } = &mut self.stage
        else {
            return;
        };
        let choices = option_choices(initial, profiles);
        let Some(axis) = choices.axes().get(*focus).copied() else {
            return;
        };
        fn moved<T: Clone + PartialEq>(values: &[T], current: &T, forward: bool) -> Option<T> {
            let index = values.iter().position(|value| value == current)?;
            let next = if forward {
                (index + 1).min(values.len() - 1)
            } else {
                index.saturating_sub(1)
            };
            values.get(next).cloned()
        }
        match axis {
            OptionAxis::Effort => {
                if let Some(effort) = moved(&choices.efforts, &draft.reasoning_effort, forward) {
                    draft.reasoning_effort = effort;
                }
            }
            OptionAxis::Speed => {
                let values: Vec<_> = choices.speeds.iter().map(|(speed, _)| *speed).collect();
                if let Some(speed) = moved(&values, &draft.speed, forward) {
                    draft.speed = speed;
                }
            }
            OptionAxis::Daybreak => {
                let values: Vec<_> = choices.daybreaks.iter().map(|(value, _)| *value).collect();
                if let Some(daybreak) = moved(&values, &draft.daybreak, forward) {
                    draft.daybreak = daybreak;
                }
            }
        }
    }
}

/// A selectable model with the provider it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelOption {
    pub preference: ModelPreference,
    pub provider: &'static str,
    /// The model list's name for it, a label only.
    pub display_name: Option<String>,
}

/// One row of the model list.
#[derive(Debug, Clone, PartialEq)]
pub enum PickerRow {
    Automatic,
    Model(ModelOption),
}

/// Provider type as written in the configuration, for display and search.
pub fn provider_label(provider_type: ProviderKind) -> &'static str {
    match provider_type {
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::AnthropicSubscription => "anthropic-subscription",
        ProviderKind::Openai => "openai",
        ProviderKind::OpenaiCodex => "openai-codex",
        ProviderKind::GithubCopilot => "github-copilot",
        ProviderKind::Openrouter => "openrouter",
        ProviderKind::OpenaiCompatible => "openai-compatible",
        ProviderKind::KimiSubscription => "kimi-subscription",
        ProviderKind::Cursor => "cursor",
        ProviderKind::OpencodeGo => "opencode-go",
        ProviderKind::Neuralwatt => "neuralwatt",
    }
}

/// Rows matching `query`, best match first. Every word of the query must match the
/// profile name, the provider type, the model ID or its display name; an empty query lists
/// everything with automatic routing first. Each profile and model is one row, whatever
/// options it has.
pub fn picker_rows(profiles: &[ProfileSummary], query: &str) -> Vec<PickerRow> {
    let mut rows: Vec<(u32, PickerRow)> = Vec::new();
    if let Some(score) = super::fuzzy::score(["automatic routing", "auto"], query) {
        rows.push((score, PickerRow::Automatic));
    }
    for preference in profile_options(profiles) {
        let provider = profiles
            .iter()
            .find(|profile| profile.name == preference.profile)
            .map_or("", |profile| provider_label(profile.provider_type));
        let display_name = display_name(&preference, profiles).map(str::to_owned);
        let model = preference.model.as_deref().unwrap_or("default");
        let joined = format!("{}/{model}", preference.profile);
        let fields = [
            preference.profile.as_str(),
            provider,
            model,
            joined.as_str(),
            display_name.as_deref().unwrap_or(""),
        ];
        if let Some(score) = super::fuzzy::score(fields, query) {
            rows.push((
                score,
                PickerRow::Model(ModelOption {
                    preference,
                    provider,
                    display_name,
                }),
            ));
        }
    }
    rows.sort_by_key(|(score, _)| *score);
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Rows of the effort option: the default effort, then each level the model offers
/// (and the current custom effort, so it stays visible).
pub fn effort_rows(
    preference: &ModelPreference,
    profiles: &[ProfileSummary],
) -> Vec<Option<String>> {
    let choices = effort_choices(preference, profiles);
    if choices.is_empty() {
        return vec![None];
    }
    let mut rows = vec![None];
    rows.extend(choices.into_iter().map(Some));
    if let Some(custom) = preference
        .reasoning_effort
        .as_ref()
        .filter(|effort| !rows.contains(&Some((*effort).clone())))
    {
        rows.push(Some(custom.clone()));
    }
    rows
}

/// What each option row offers for `initial`'s model; the values `initial` holds stay
/// choosable.
pub fn option_choices(initial: &ModelPreference, profiles: &[ProfileSummary]) -> OptionChoices {
    let options = attribute_options(initial, profiles);
    OptionChoices {
        efforts: effort_rows(initial, profiles),
        speeds: options.speed.choices(initial.speed),
        daybreaks: options.daybreak.choices(initial.daybreak),
    }
}

/// The speeds and Daybreak programs the preference's model is listed with.
pub fn attribute_options(
    preference: &ModelPreference,
    profiles: &[ProfileSummary],
) -> AttributeOptions {
    let Some(profile) = profiles
        .iter()
        .find(|profile| profile.name == preference.profile)
    else {
        return AttributeOptions::default();
    };
    let model = preference.model.as_ref().or(profile.default_model.as_ref());
    AttributeOptions::of(
        profile.attributes,
        Some(profile.provider_type),
        model.and_then(|model| profile.details.get(model)),
    )
}

/// The model list's name of the preference's model, when it was read and has one.
pub fn display_name<'a>(
    preference: &ModelPreference,
    profiles: &'a [ProfileSummary],
) -> Option<&'a str> {
    let profile = profiles
        .iter()
        .find(|profile| profile.name == preference.profile)?;
    let model = preference
        .model
        .as_ref()
        .or(profile.default_model.as_ref())?;
    profile.details.get(model)?.display_name.as_deref()
}

/// The profile and model ID: what tells a selection apart.
pub fn preference_label(preference: &ModelPreference) -> String {
    format!(
        "{} / {}",
        preference.profile,
        preference.model.as_deref().unwrap_or("default")
    )
}

/// How a selection is named on the composer's button: the display name (else the profile and
/// model ID), the effort and the attributes it sends.
pub fn selection_label(preference: &ModelPreference, profiles: &[ProfileSummary]) -> String {
    let mut parts = vec![
        display_name(preference, profiles)
            .map_or_else(|| preference_label(preference), str::to_owned),
    ];
    parts.extend(preference.reasoning_effort.clone());
    parts.extend(attributes_label(preference.speed, preference.daybreak));
    parts.join(" · ")
}

pub fn profile_options(profiles: &[ProfileSummary]) -> Vec<ModelPreference> {
    profiles
        .iter()
        .flat_map(|profile| {
            let mut models = profile.models.clone();
            if let Some(default) = &profile.default_model
                && !models.contains(default)
            {
                models.push(default.clone());
            }
            if models.is_empty() {
                vec![ModelPreference {
                    profile: profile.name.clone(),
                    model: None,
                    reasoning_effort: None,
                    daybreak: Default::default(),
                    speed: Default::default(),
                }]
            } else {
                models
                    .into_iter()
                    .map(|model| ModelPreference {
                        profile: profile.name.clone(),
                        model: Some(model),
                        reasoning_effort: None,
                        daybreak: Default::default(),
                        speed: Default::default(),
                    })
                    .collect()
            }
        })
        .collect()
}

/// Whether two preferences select the same profile and model, ignoring effort and attributes.
pub fn same_model(a: &ModelPreference, b: &ModelPreference) -> bool {
    a.profile == b.profile && a.model == b.model
}

/// Effort levels offered for the preference's model (explicit or profile default).
pub fn effort_choices(preference: &ModelPreference, profiles: &[ProfileSummary]) -> Vec<String> {
    let profile = profiles
        .iter()
        .find(|profile| profile.name == preference.profile);
    // Cursor encodes effort in sibling model IDs; the picker does not resolve those.
    if profile.is_some_and(|profile| profile.provider_type == ProviderKind::Cursor) {
        return Vec::new();
    }
    let selected_model = preference
        .model
        .as_ref()
        .or_else(|| profile.and_then(|profile| profile.default_model.as_ref()));
    let levels = profile.and_then(|profile| profile.effort_levels.get(selected_model?));
    // Only the levels a model lists explicitly are offered, never the common defaults: the
    // Anthropic clients send an effort only for models with a known mapping. For a Claude
    // subscription the core lists what each of its models accepts.
    if profile.is_some_and(|profile| {
        matches!(
            profile.provider_type,
            ProviderKind::Anthropic | ProviderKind::AnthropicSubscription
        )
    }) {
        return levels.cloned().unwrap_or_default();
    }
    super::effort::effort_choices(levels.map(Vec::as_slice))
}

/// Use the center of the offered order, favoring the lower of two known levels.
fn middle_effort(choices: &[String]) -> Option<&String> {
    if let Some(medium) = choices.iter().find(|effort| *effort == "medium") {
        return Some(medium);
    }
    let right = choices.len() / 2;
    let at_right = choices.get(right)?;
    if choices.len() % 2 == 1 {
        return Some(at_right);
    }
    let at_left = &choices[right - 1];
    let rank = |effort: &str| {
        DEFAULT_EFFORT_LEVELS
            .iter()
            .position(|&level| level == effort)
    };
    match (rank(at_left), rank(at_right)) {
        (Some(left), Some(right)) if right < left => Some(at_right),
        _ => Some(at_left),
    }
}

/// Selects `next`. The current effort is kept only when the new model offers it. The current
/// speed and Daybreak are kept as they are for the same model (a saved value is never dropped
/// by opening the options), and for another model only when it offers them.
pub fn switch_model(
    current: Option<&ModelPreference>,
    mut next: ModelPreference,
    profiles: &[ProfileSummary],
) -> ModelPreference {
    next.reasoning_effort = current
        .and_then(|current| current.reasoning_effort.clone())
        .filter(|effort| effort_choices(&next, profiles).contains(effort));
    if let Some(current) = current {
        if same_model(current, &next) {
            next.speed = current.speed;
            next.daybreak = current.daybreak;
        } else {
            let options = attribute_options(&next, profiles);
            if options.speed.offers(current.speed) {
                next.speed = current.speed;
            }
            if options.daybreak.offers(current.daybreak) {
                next.daybreak = current.daybreak;
            }
        }
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(
        name: &str,
        provider_type: ProviderKind,
        models: &[&str],
        effort_levels: &[(&str, &[&str])],
    ) -> ProfileSummary {
        ProfileSummary {
            name: name.into(),
            provider_type,
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            default_model: models.first().map(|model| (*model).to_owned()),
            effort_levels: effort_levels
                .iter()
                .map(|(model, levels)| {
                    (
                        (*model).to_owned(),
                        levels.iter().map(|level| (*level).to_owned()).collect(),
                    )
                })
                .collect(),
            attributes: Default::default(),
            details: Default::default(),
        }
    }

    fn preference(profile: &str, model: &str) -> ModelPreference {
        ModelPreference {
            profile: profile.into(),
            model: Some(model.into()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }
    }

    fn labels(rows: &[PickerRow]) -> Vec<String> {
        rows.iter()
            .map(|row| match row {
                PickerRow::Automatic => "auto".into(),
                PickerRow::Model(option) => preference_label(&option.preference),
            })
            .collect()
    }

    #[test]
    fn rows_rank_prefix_before_contains_and_search_provider_fields() {
        let profiles = [
            profile("work", ProviderKind::Anthropic, &["claude-opus"], &[]),
            profile(
                "claude-max",
                ProviderKind::AnthropicSubscription,
                &["haiku"],
                &[],
            ),
            profile("gw", ProviderKind::OpenaiCompatible, &["opus-like"], &[]),
        ];
        // (query, expected rows in order)
        for (query, expected) in [
            (
                "",
                vec![
                    "auto",
                    "work / claude-opus",
                    "claude-max / haiku",
                    "gw / opus-like",
                ],
            ),
            (
                "opus",
                vec!["gw / opus-like", "work / claude-opus", "claude-max / haiku"],
            ),
            ("claude", vec!["work / claude-opus", "claude-max / haiku"]),
            ("subscription", vec!["claude-max / haiku"]),
            ("openai-compatible opus", vec!["gw / opus-like"]),
            ("work/claude", vec!["work / claude-opus"]),
            ("xyz", vec![]),
        ] {
            assert_eq!(
                labels(&picker_rows(&profiles, query)),
                expected,
                "{query:?}"
            );
        }
    }

    #[test]
    fn effort_choices_by_provider_type() {
        let levels: &[(&str, &[&str])] = &[("m", &["low", "high"])];
        let cases = [
            // Anthropic API: explicit levels only, never the common defaults.
            (ProviderKind::Anthropic, "m", vec!["low", "high"]),
            (ProviderKind::Anthropic, "unlisted", vec![]),
            // Cursor never offers effort: it would need sibling-ID resolution.
            (ProviderKind::Cursor, "m", vec![]),
            (ProviderKind::OpenaiCompatible, "m", vec!["low", "high"]),
        ];
        for (provider_type, model_id, expected) in cases {
            let profiles = [profile("p", provider_type, &["m", "unlisted"], levels)];
            assert_eq!(
                effort_choices(&preference("p", model_id), &profiles),
                expected,
                "{provider_type:?} {model_id}"
            );
        }
    }

    #[test]
    fn middle_effort_uses_the_offered_order_except_for_medium_and_known_ties() {
        let cases: &[(&[&str], Option<&str>)] = &[
            (&["medium", "low", "high"], Some("medium")),
            (&["high", "low", "max"], Some("low")),
            (&["max", "low", "high", "none"], Some("low")),
            (&["max", "high", "low", "none"], Some("low")),
            (&["custom-first", "custom-second"], Some("custom-first")),
            (&["high", "custom"], Some("high")),
            (&[], None),
            (&["custom"], Some("custom")),
            (&["none"], Some("none")),
        ];
        for &(levels, expected) in cases {
            let choices = levels
                .iter()
                .map(|level| (*level).into())
                .collect::<Vec<_>>();
            assert_eq!(
                middle_effort(&choices).map(String::as_str),
                expected,
                "{levels:?}"
            );
        }
    }

    #[test]
    fn suggesting_effort_respects_the_current_model_and_its_choices() {
        let profiles = [profile(
            "p",
            ProviderKind::Anthropic,
            &["target", "offered", "plain"],
            &[
                ("target", &["low", "medium", "high"]),
                ("offered", &["high", "max"]),
            ],
        )];
        let row = picker_rows(&profiles, "target").remove(0);
        let cases = [
            (None, Some("medium"), None),
            (Some(("target", Some("high"))), Some("high"), Some("high")),
            (Some(("target", None)), None, None),
            (Some(("target", Some("stale-custom"))), None, None),
            (Some(("offered", Some("high"))), Some("high"), Some("high")),
            (Some(("offered", Some("max"))), Some("medium"), None),
            (Some(("offered", None)), None, None),
            (Some(("plain", None)), Some("medium"), None),
        ];
        for (current, in_new_draft, elsewhere) in cases {
            let preference = current.map(|(model, effort)| ModelPreference {
                reasoning_effort: effort.map(str::to_owned),
                ..preference("p", model)
            });
            for (suggest, expected) in [(true, in_new_draft), (false, elsewhere)] {
                let mut state = ModelPickerState::default();
                state.open(preference.as_ref(), &profiles);
                assert_eq!(
                    state.choose_row(&row, preference.as_ref(), &profiles, suggest),
                    None
                );
                assert_eq!(
                    state.draft_mut().unwrap().reasoning_effort.as_deref(),
                    expected,
                    "{current:?}, suggest: {suggest}"
                );
            }
        }
    }

    #[test]
    fn a_proposed_effort_removed_from_the_catalog_is_refused_without_a_new_proposal() {
        let mut profiles = [profile(
            "p",
            ProviderKind::Anthropic,
            &["m"],
            &[("m", &["medium", "high"])],
        )];
        let row = picker_rows(&profiles, "m").remove(0);
        let mut state = ModelPickerState::default();
        state.open(None, &profiles);
        assert_eq!(state.choose_row(&row, None, &profiles, true), None);
        assert_eq!(
            state.draft_mut().unwrap().reasoning_effort.as_deref(),
            Some("medium")
        );
        profiles[0]
            .effort_levels
            .insert("m".into(), vec!["high".into()]);
        assert_eq!(state.apply(&profiles), None);
        assert!(state.open && state.refused);
        assert_eq!(state.draft_mut().unwrap().reasoning_effort, None);
    }

    #[test]
    fn choosing_a_row_applies_directly_or_moves_to_the_effort_step() {
        let profiles = [
            profile(
                "p",
                ProviderKind::OpenaiCompatible,
                &["plain", "deep"],
                &[("deep", &["low", "high"])],
            ),
            profile("c", ProviderKind::Cursor, &["composer-2.5"], &[]),
        ];
        let row = |profile: &str, model: &str| {
            PickerRow::Model(ModelOption {
                preference: preference(profile, model),
                provider: "",
                display_name: None,
            })
        };
        let mut state = ModelPickerState::default();
        state.open(None, &profiles);
        // A model without effort levels is final at once.
        assert_eq!(
            state.choose_row(&row("c", "composer-2.5"), None, &profiles, false),
            Some(Some(preference("c", "composer-2.5")))
        );
        assert!(!state.open);
        // A model with levels waits for the effort step, which starts on the kept effort.
        state.open(None, &profiles);
        let current = ModelPreference {
            reasoning_effort: Some("high".into()),
            ..preference("p", "plain")
        };
        assert_eq!(
            state.choose_row(&row("p", "deep"), Some(&current), &profiles, false),
            None
        );
        let kept = ModelPreference {
            reasoning_effort: Some("high".into()),
            ..preference("p", "deep")
        };
        assert_eq!(
            state.stage,
            PickerStage::Options {
                draft: kept.clone(),
                initial: kept,
                saved: None,
                focus: 0,
            }
        );
        // Left to the start is Default effort, which clears it; Apply takes the draft.
        state.step_value(&profiles, false);
        state.step_value(&profiles, false);
        assert_eq!(state.apply(&profiles), Some(Some(preference("p", "deep"))));
        assert!(!state.open);
        // Automatic routing is final at once.
        state.open(Some(&current), &profiles);
        assert_eq!(
            state.choose_row(&PickerRow::Automatic, None, &profiles, false),
            Some(None)
        );
    }

    #[test]
    fn opening_highlights_the_current_model() {
        let profiles = [profile(
            "p",
            ProviderKind::OpenaiCompatible,
            &["a", "b"],
            &[],
        )];
        let mut state = ModelPickerState::default();
        state.open(Some(&preference("p", "b")), &profiles);
        assert_eq!(state.selected, 2);
        state.open(None, &profiles);
        assert_eq!(state.selected, 0);
    }

    // Given: a Claude subscription whose levels per model are what the core resolved
    // When: the choices for the default model, a listed model, an empty one and an unlisted one
    //       are asked for
    // Then: exactly what the core listed is offered (nothing is computed here), and a model it
    //       did not list has none
    #[test]
    fn claude_effort_choices_are_the_levels_the_core_resolved() {
        let profiles = [ProfileSummary {
            name: "claude".into(),
            provider_type: ProviderKind::AnthropicSubscription,
            models: vec![],
            default_model: Some("claude-sonnet-5-5".into()),
            effort_levels: [
                (
                    "claude-sonnet-5-5".into(),
                    vec!["low".into(), "medium".into(), "high".into()],
                ),
                (
                    "claude-sonnet-4-5".into(),
                    vec!["high".into(), "low".into()],
                ),
                ("claude-opus-4-7".into(), vec![]),
            ]
            .into(),
            attributes: Default::default(),
            details: Default::default(),
        }];
        for (model, expected) in [
            (None, vec!["low", "medium", "high"]),
            (Some("claude-sonnet-4-5"), vec!["high", "low"]),
            (Some("claude-opus-4-7"), vec![]),
            (Some("unknown"), vec![]),
        ] {
            let preference = ModelPreference {
                profile: "claude".into(),
                model: model.map(str::to_owned),
                reasoning_effort: None,
                daybreak: Default::default(),
                speed: Default::default(),
            };
            assert_eq!(
                effort_choices(&preference, &profiles),
                expected,
                "{model:?}"
            );
        }
    }

    mod attributes {
        use super::*;
        use workbench_protocol::namespaces::settings::CapabilityState::{
            self, Supported, Unknown, Unsupported,
        };

        fn caps(
            id: &str,
            [fast, ultrafast, blue, red]: [CapabilityState; 4],
        ) -> (String, ModelCapabilities) {
            (
                id.into(),
                ModelCapabilities {
                    id: id.into(),
                    display_name: Some(format!("Display {id}")),
                    reasoning_efforts: vec![],
                    default_reasoning_effort: None,
                    fast,
                    ultrafast,
                    daybreak_blue: blue,
                    daybreak_red: red,
                },
            )
        }

        /// A Codex profile with no effort levels configured, so only the attributes decide.
        fn codex(details: Vec<(String, ModelCapabilities)>) -> [ProfileSummary; 1] {
            let mut summary = profile(
                "codex",
                ProviderKind::OpenaiCodex,
                &["two", "three", "unread"],
                &[("two", &[]), ("three", &[]), ("unread", &[])],
            );
            summary.attributes = AttributeReach {
                fast: true,
                catalog: true,
                fast_not_enabled: false,
            };
            summary.details = details.into_iter().collect();
            [summary]
        }

        fn profiles() -> [ProfileSummary; 1] {
            codex(vec![
                caps("two", [Supported, Unsupported, Supported, Unsupported]),
                caps("three", [Supported, Supported, Supported, Supported]),
            ])
        }

        fn row(model: &str) -> PickerRow {
            PickerRow::Model(ModelOption {
                preference: preference("codex", model),
                provider: "",
                display_name: None,
            })
        }

        // Given: a model offering two speeds and two programs, and one offering three of each
        // Then: two choices make a row of two, three a row of three; only offered values and
        //       the defaults are among them
        #[test]
        fn rows_hold_what_the_model_offers_two_or_three() {
            let profiles = profiles();
            let two = option_choices(&preference("codex", "two"), &profiles);
            assert_eq!(
                two.speeds,
                vec![
                    (ModelSpeed::Standard, Some(Offer::Offered)),
                    (ModelSpeed::Fast, Some(Offer::Offered))
                ]
            );
            assert_eq!(two.daybreaks.len(), 2);
            assert_eq!(two.axes(), vec![OptionAxis::Speed, OptionAxis::Daybreak]);
            let three = option_choices(&preference("codex", "three"), &profiles);
            assert_eq!(three.speeds.len(), 3);
            assert_eq!(three.daybreaks.len(), 3);
            // A model the list was not read for has nothing to choose but the defaults.
            assert!(
                option_choices(&preference("codex", "unread"), &profiles)
                    .axes()
                    .is_empty()
            );
        }

        // Given: the options step of a model
        // When: values are changed and Back is pressed, then changed and applied
        // Then: Back chooses nothing; Apply chooses exactly the draft
        #[test]
        fn options_are_a_draft_until_apply() {
            let profiles = profiles();
            let mut state = ModelPickerState::default();
            state.open(None, &profiles);
            assert_eq!(
                state.choose_row(&row("three"), None, &profiles, false),
                None
            );
            state.step_value(&profiles, true);
            state.step_value(&profiles, true);
            assert_eq!(state.draft_mut().unwrap().speed, ModelSpeed::Ultrafast);
            state.back();
            assert!(state.open);
            assert_eq!(state.stage, PickerStage::Models);
            assert_eq!(
                state.choose_row(&row("three"), None, &profiles, false),
                None
            );
            assert_eq!(state.draft_mut().unwrap().speed, ModelSpeed::Standard);
            state.step_value(&profiles, true);
            state.move_focus(&profiles, true);
            state.step_value(&profiles, true);
            assert_eq!(
                state.apply(&profiles),
                Some(Some(ModelPreference {
                    speed: ModelSpeed::Fast,
                    daybreak: DaybreakAccess::Blue,
                    ..preference("codex", "three")
                }))
            );
            assert!(!state.open);
        }

        // Given: Neuralwatt and OpenCode Go profiles whose adapter sends a service tier, and a
        //        model list that supports fast for one model only
        // Then: the chat picker offers no Fast for a model without that support, as Routing does,
        //       and offers it for the model with it; a saved Fast stays among the choices
        //       and is not carried over to another model
        #[test]
        fn neuralwatt_and_opencode_go_offer_fast_only_for_a_supporting_model() {
            for kind in [ProviderKind::Neuralwatt, ProviderKind::OpencodeGo] {
                let mut summary = profile("turbo", kind, &["plain", "speedy"], &[]);
                summary.attributes = AttributeReach {
                    fast: true,
                    catalog: false,
                    fast_not_enabled: false,
                };
                summary.details = [
                    caps("plain", [Unsupported; 4]),
                    caps("speedy", [Supported, Unsupported, Unsupported, Unsupported]),
                ]
                .into_iter()
                .collect();
                let profiles = [summary];
                let speeds = |model: &str, saved: ModelSpeed| {
                    let preference = ModelPreference {
                        speed: saved,
                        ..preference("turbo", model)
                    };
                    option_choices(&preference, &profiles).speeds
                };
                assert_eq!(
                    speeds("plain", ModelSpeed::Standard),
                    vec![(ModelSpeed::Standard, Some(Offer::Offered))],
                    "{kind:?}"
                );
                assert_eq!(
                    speeds("speedy", ModelSpeed::Standard),
                    vec![
                        (ModelSpeed::Standard, Some(Offer::Offered)),
                        (ModelSpeed::Fast, Some(Offer::Offered))
                    ],
                    "{kind:?}"
                );
                assert_eq!(
                    speeds("plain", ModelSpeed::Fast),
                    vec![
                        (ModelSpeed::Standard, Some(Offer::Offered)),
                        (ModelSpeed::Fast, Some(Offer::NotOffered))
                    ],
                    "{kind:?}"
                );
                let saved = ModelPreference {
                    speed: ModelSpeed::Fast,
                    ..preference("turbo", "speedy")
                };
                assert_eq!(
                    switch_model(Some(&saved), preference("turbo", "plain"), &profiles).speed,
                    ModelSpeed::Standard,
                    "{kind:?}"
                );
                assert_eq!(
                    switch_model(Some(&saved), preference("turbo", "speedy"), &profiles).speed,
                    ModelSpeed::Fast,
                    "{kind:?}"
                );
            }
        }

        // Given: a Custom profile, with Fast turned on in its settings or not
        // Then: the chat picker offers Fast only when it is turned on, as Routing does; a saved Fast
        //       stays among the choices marked as not enabled, and is kept on the same model
        #[test]
        fn custom_fast_follows_the_provider_setting() {
            let custom = |not_enabled: bool| {
                let mut summary = profile("local", ProviderKind::OpenaiCompatible, &["m"], &[]);
                summary.attributes = AttributeReach {
                    fast: true,
                    catalog: false,
                    fast_not_enabled: not_enabled,
                };
                [summary]
            };
            let speeds = |profiles: &[ProfileSummary], saved: ModelSpeed| {
                let preference = ModelPreference {
                    speed: saved,
                    ..preference("local", "m")
                };
                option_choices(&preference, profiles).speeds
            };
            let on = custom(false);
            assert_eq!(
                speeds(&on, ModelSpeed::Standard),
                vec![
                    (ModelSpeed::Standard, Some(Offer::Offered)),
                    (ModelSpeed::Fast, Some(Offer::Offered))
                ]
            );
            let off = custom(true);
            assert_eq!(
                speeds(&off, ModelSpeed::Standard),
                vec![(ModelSpeed::Standard, Some(Offer::Offered))]
            );
            assert_eq!(
                speeds(&off, ModelSpeed::Fast),
                vec![
                    (ModelSpeed::Standard, Some(Offer::Offered)),
                    (ModelSpeed::Fast, Some(Offer::NotEnabled))
                ]
            );
            let saved = ModelPreference {
                speed: ModelSpeed::Fast,
                ..preference("local", "m")
            };
            assert_eq!(
                switch_model(Some(&saved), preference("local", "m"), &off).speed,
                ModelSpeed::Fast
            );
        }

        // Given: a saved Fast the model list does not confirm
        // When: the options are opened for that model and for another one
        // Then: for the same model it is kept and can be put back after turning it off; another
        //       model that does not offer it starts without it
        #[test]
        fn a_saved_unconfirmed_value_is_kept_but_not_carried_to_another_model() {
            let profiles = codex(vec![
                caps("two", [Unknown, Unsupported, Supported, Unsupported]),
                caps("three", [Unsupported, Supported, Supported, Supported]),
            ]);
            let saved = ModelPreference {
                speed: ModelSpeed::Fast,
                ..preference("codex", "two")
            };
            let mut state = ModelPickerState::default();
            state.open(Some(&saved), &profiles);
            assert_eq!(
                state.choose_row(&row("two"), Some(&saved), &profiles, false),
                None
            );
            let PickerStage::Options { initial, .. } = &state.stage else {
                panic!("the options step")
            };
            assert_eq!(
                option_choices(initial, &profiles).speeds,
                vec![
                    (ModelSpeed::Standard, Some(Offer::Offered)),
                    (ModelSpeed::Fast, Some(Offer::Unconfirmed))
                ]
            );
            state.step_value(&profiles, false);
            assert_eq!(state.draft_mut().unwrap().speed, ModelSpeed::Standard);
            state.step_value(&profiles, true);
            assert_eq!(state.draft_mut().unwrap().speed, ModelSpeed::Fast);
            assert_eq!(
                switch_model(Some(&saved), preference("codex", "three"), &profiles).speed,
                ModelSpeed::Standard
            );
            let blue = ModelPreference {
                daybreak: DaybreakAccess::Blue,
                ..saved
            };
            assert_eq!(
                switch_model(Some(&blue), preference("codex", "three"), &profiles).daybreak,
                DaybreakAccess::Blue
            );
        }

        #[test]
        fn the_label_names_the_display_name_effort_and_attributes() {
            let profiles = profiles();
            let chosen = ModelPreference {
                reasoning_effort: Some("high".into()),
                speed: ModelSpeed::Fast,
                daybreak: DaybreakAccess::Blue,
                ..preference("codex", "two")
            };
            assert_eq!(
                selection_label(&chosen, &profiles),
                "Display two · high · Fast · Daybreak Blue"
            );
            assert_eq!(
                selection_label(&preference("codex", "unread"), &profiles),
                "codex / unread"
            );
        }

        // Given: the options of a model that offers Blue, with Blue chosen in the draft
        // When: the model list changes while the picker is open (Blue no longer offered) and
        //       Apply is pressed; then the draft is applied again as it was put back
        // Then: the first Apply chooses nothing, puts Blue back to the saved Off and asks to
        //       choose again; the second chooses Off. A saved unconfirmed value is applied as is
        #[test]
        fn apply_takes_only_values_the_current_list_still_offers() {
            let offered = profiles();
            let mut state = ModelPickerState::default();
            state.open(None, &offered);
            assert_eq!(state.choose_row(&row("three"), None, &offered, false), None);
            state.draft_mut().unwrap().daybreak = DaybreakAccess::Blue;
            let changed = codex(vec![
                caps("two", [Supported, Unsupported, Supported, Unsupported]),
                caps("three", [Supported, Supported, Unsupported, Unsupported]),
            ]);
            assert_eq!(state.apply(&changed), None);
            assert!(state.open && state.refused);
            assert_eq!(state.draft_mut().unwrap().daybreak, DaybreakAccess::Off);
            assert_eq!(
                state.apply(&changed),
                Some(Some(preference("codex", "three")))
            );
            assert!(!state.refused);

            let saved = ModelPreference {
                speed: ModelSpeed::Fast,
                ..preference("codex", "two")
            };
            let unread = codex(vec![]);
            state.open(Some(&saved), &unread);
            assert_eq!(
                state.choose_row(&row("two"), Some(&saved), &unread, false),
                None
            );
            assert_eq!(state.apply(&unread), Some(Some(saved)));
        }

        // Given: an effort carried from another model, and an effort saved for this model
        // When: the profile list changes while the picker is open and Apply is pressed
        // Then: the carried, now-unoffered effort is refused, but this model's saved value stays
        #[test]
        fn apply_checks_offered_efforts_but_keeps_this_models_saved_effort() {
            let row = |model: &str| {
                PickerRow::Model(ModelOption {
                    preference: preference("p", model),
                    provider: "",
                    display_name: None,
                })
            };
            let offered = [profile(
                "p",
                ProviderKind::OpenaiCompatible,
                &["source", "target"],
                &[("target", &["high"])],
            )];
            let changed = [profile(
                "p",
                ProviderKind::OpenaiCompatible,
                &["source", "target"],
                &[("target", &["low"])],
            )];

            let carried = ModelPreference {
                reasoning_effort: Some("high".into()),
                ..preference("p", "source")
            };
            let mut state = ModelPickerState::default();
            state.open(Some(&carried), &offered);
            assert_eq!(
                state.choose_row(&row("target"), Some(&carried), &offered, false),
                None
            );
            assert_eq!(
                state.draft_mut().unwrap().reasoning_effort.as_deref(),
                Some("high")
            );
            assert_eq!(state.apply(&changed), None);
            assert!(state.refused);
            assert_eq!(state.draft_mut().unwrap().reasoning_effort, None);
            assert_eq!(state.apply(&changed), Some(Some(preference("p", "target"))));

            let saved = ModelPreference {
                reasoning_effort: Some("high".into()),
                ..preference("p", "target")
            };
            state.open(Some(&saved), &offered);
            assert_eq!(
                state.choose_row(&row("target"), Some(&saved), &offered, false),
                None
            );
            assert_eq!(state.apply(&changed), Some(Some(saved.clone())));
            assert_eq!(state.stage, PickerStage::Models);
        }

        // Given: `two` at Blue chosen, and `three`, which offers Blue too
        // When: `three` is picked (its options open with the Blue carried over), its Blue stops
        //       being offered while the picker is open, and Apply is pressed
        // Then: nothing is chosen: Blue was chosen for `two`, not for `three`; it is put back to
        //       Off and Apply then chooses `three` at Off
        #[test]
        fn a_value_carried_from_another_model_is_judged_on_apply() {
            let offered = profiles();
            let saved = ModelPreference {
                daybreak: DaybreakAccess::Blue,
                ..preference("codex", "two")
            };
            let mut state = ModelPickerState::default();
            state.open(Some(&saved), &offered);
            assert_eq!(
                state.choose_row(&row("three"), Some(&saved), &offered, false),
                None
            );
            assert_eq!(state.draft_mut().unwrap().daybreak, DaybreakAccess::Blue);
            let changed = codex(vec![
                caps("two", [Supported, Unsupported, Supported, Unsupported]),
                caps("three", [Supported, Supported, Unsupported, Unsupported]),
            ]);
            assert_eq!(state.apply(&changed), None);
            assert!(state.open && state.refused);
            assert_eq!(state.draft_mut().unwrap().daybreak, DaybreakAccess::Off);
            assert_eq!(
                state.apply(&changed),
                Some(Some(preference("codex", "three")))
            );
        }
    }
}
