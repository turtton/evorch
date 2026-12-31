//! Routing, Agent roles and role profiles: the form-shaped view the settings screens edit and
//! the commands that save one item of it.
//!
//! * The view is one **role profile** of the saved file (`default` is the top-level
//!   `[routing]` / `[agents]`): its routes, the role bindings, and what a screen needs to
//!   offer choices (provider names, models with their kind, what a route can be used for,
//!   the effort levels a route accepts). It is read from the file alone (the built-in layer
//!   and `config.toml`): included files and the environment are not part of it, and the core
//!   checks every save in its layered configuration, except `providers[].attributes.fast_not_enabled`,
//!   which follows the layered `supports_fast` of the same read (the value the provider screen shows).
//!   [`BindingSettingsView::image_input`] is not part of the editable view: it also uses the
//!   models.dev data the core holds.
//! * A command changes **one item** of one profile: a route, a role with its categories, or a
//!   whole profile (create, delete). Every command quotes the revision the view was read at
//!   and ends as a settings operation, like the other saves; none of them applies anything
//!   (`reload_models` does).
//! * Nothing here is a TOML patch: values are the ones a form shows. What a value means
//!   (names, kinds, inheritance, references between routes and chains) is decided by the
//!   core, and a refusal comes back as the operation's message.
//! * A profile the screen cannot edit safely (the file does not load, or what it holds does
//!   not fit the bounds below) is answered with a [`SettingsProblem`] and no content, never
//!   with a cut-off view that could be saved.
use super::{
    MAX_MODELS, MAX_PROVIDERS, ModelKind, ProviderKind, SettingsProblem, SettingsRevision,
};
use crate::{
    ids::OperationId,
    limits::MAX_NAME_BYTES,
    validation::{ValidationError, check_count, check_line},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Most routes a profile view holds.
pub const MAX_ROUTES: usize = 256;
/// Most candidates one route holds.
pub const MAX_ROUTE_CANDIDATES: usize = 32;
/// Most entries one chain holds.
pub const MAX_CHAIN_ENTRIES: usize = 16;
/// Most role profiles a view lists, `default` included.
pub const MAX_ROLE_PROFILES: usize = 64;
/// Most roles a view holds (there are eleven).
pub const MAX_ROLES: usize = 16;
/// Most categories one role holds.
pub const MAX_ROLE_CATEGORIES: usize = 32;
/// Most effort levels listed for a route.
pub const MAX_EFFORTS: usize = 32;
/// Most roles and categories listed as users of a route.
pub const MAX_ROUTE_USERS: usize = 64;
/// Most image input warnings one of the two checked bindings holds: every candidate of every
/// entry of its chain.
pub const MAX_IMAGE_INPUT_WARNINGS_PER_TARGET: usize = MAX_CHAIN_ENTRIES * MAX_ROUTE_CANDIDATES;
/// Longest preset reference or effort, in bytes.
const MAX_REFERENCE: usize = MAX_NAME_BYTES;
/// Longest decimal text of a temperature.
pub const MAX_TEMPERATURE_BYTES: usize = 32;
/// Highest temperature an override may carry.
pub const MAX_TEMPERATURE: f64 = 2.0;

fn invalid(field: &'static str, reason: &'static str) -> ValidationError {
    ValidationError::OutOfRange { field, reason }
}

fn is_false(value: &bool) -> bool {
    !*value
}

// ---- values -----------------------------------------------------------------

/// One candidate of a route: a provider profile, optionally with a model override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteCandidate {
    pub provider_profile: String,
    /// Without it the profile's default model is used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Added by the automatic grouping of the same model.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto: bool,
    /// Absent means standard.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::ModelSpeed::is_default"
    )]
    pub speed: crate::model_attributes::ModelSpeed,
    /// Absent means off.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::DaybreakAccess::is_default"
    )]
    pub daybreak: crate::model_attributes::DaybreakAccess,
}

impl RouteCandidate {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line(
            "candidate.provider_profile",
            &self.provider_profile,
            MAX_NAME_BYTES,
            false,
        )?;
        if let Some(model) = &self.model {
            check_line("candidate.model", model, MAX_NAME_BYTES, false)?;
        }
        Ok(())
    }
}

/// One entry of a role's or category's chain: a route and the effort sent to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainEntry {
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    /// What the stage does when none of its candidates can take a new run. The last entry always
    /// waits whatever it says.
    #[serde(default, skip_serializing_if = "ChainWhenUnavailable::is_wait")]
    pub when_unavailable: ChainWhenUnavailable,
}

/// What a chain entry does when none of its candidates can take a new run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainWhenUnavailable {
    /// Wait in this entry for a candidate (the default).
    #[default]
    Wait,
    /// Move on to the next entry.
    NextPool,
}

impl ChainWhenUnavailable {
    /// Whether this is the default, which is left out of the wire form.
    pub fn is_wait(&self) -> bool {
        matches!(self, Self::Wait)
    }
}

impl ChainEntry {
    fn validate(&self) -> Result<(), ValidationError> {
        check_line("chain.route", &self.route, MAX_NAME_BYTES, false)?;
        if let Some(effort) = &self.reasoning_effort {
            check_line("chain.reasoning_effort", effort, MAX_REFERENCE, false)?;
        }
        if let Some(preset) = &self.preset {
            check_line("chain.preset", preset, MAX_REFERENCE, false)?;
        }
        Ok(())
    }
}

/// Generation overrides. The temperature is a decimal text so the commands stay `Eq` and no
/// precision is lost on the way; `None` and `"0"` are different values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerationOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

impl GenerationOverrides {
    /// The text a temperature travels as: the plain decimal, or the exponent form only where the
    /// plain one does not fit [`MAX_TEMPERATURE_BYTES`] (a tiny value such as `1e-50`). The core
    /// and the screens both write it this way, so a saved value comes back and is sent again.
    #[must_use]
    pub fn temperature_text(value: f64) -> String {
        let plain = value.to_string();
        if plain.len() <= MAX_TEMPERATURE_BYTES {
            plain
        } else {
            format!("{value:e}")
        }
    }

    /// The temperature as a number.
    ///
    /// # Errors
    /// The text is not a finite decimal in `0..=2`.
    pub fn temperature_value(&self) -> Result<Option<f64>, ValidationError> {
        self.temperature
            .as_deref()
            .map(|text| {
                check_line("temperature", text, MAX_TEMPERATURE_BYTES, false)?;
                let value: f64 = text
                    .parse()
                    .map_err(|_| invalid("temperature", "not a decimal number"))?;
                if value.is_finite() && (0.0..=MAX_TEMPERATURE).contains(&value) {
                    Ok(value)
                } else {
                    Err(invalid("temperature", "out of range"))
                }
            })
            .transpose()
    }

    fn validate(&self) -> Result<(), ValidationError> {
        self.temperature_value()?;
        if self.max_tokens == Some(0) {
            return Err(invalid("max_tokens", "must be 1 or more"));
        }
        Ok(())
    }
}

/// What a role or one of its categories is bound to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingValue {
    /// The chain, in order. Empty: not set here (the role is inherited).
    #[serde(default)]
    pub models: Vec<ChainEntry>,
    /// Worker-only final-review candidates; an empty chain is not set here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_models: Vec<ChainEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub family_presets: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub generation: GenerationOverrides,
}

impl BindingValue {
    fn validate(&self) -> Result<(), ValidationError> {
        check_count("binding.models", self.models.len(), MAX_CHAIN_ENTRIES)?;
        self.models.iter().try_for_each(ChainEntry::validate)?;
        check_count(
            "binding.review_models",
            self.review_models.len(),
            MAX_CHAIN_ENTRIES,
        )?;
        self.review_models
            .iter()
            .try_for_each(ChainEntry::validate)?;
        if let Some(preset) = &self.preset {
            check_line("binding.preset", preset, MAX_REFERENCE, false)?;
        }
        check_count("binding.family_presets", self.family_presets.len(), 6)?;
        for (family, preset) in &self.family_presets {
            if !matches!(
                family.as_str(),
                "claude" | "openai-reasoning" | "gpt" | "gemini" | "kimi" | "generic"
            ) {
                return Err(invalid("binding.family_presets", "unknown model family"));
            }
            check_line("binding.family_presets", preset, MAX_REFERENCE, false)?;
        }
        self.generation.validate()
    }
}

/// One category of a role with its override.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CategoryBinding {
    pub category: String,
    pub binding: BindingValue,
}

fn validate_categories(categories: &[CategoryBinding]) -> Result<(), ValidationError> {
    check_count("categories", categories.len(), MAX_ROLE_CATEGORIES)?;
    for category in categories {
        check_line("category", &category.category, MAX_NAME_BYTES, false)?;
        category.binding.validate()?;
    }
    Ok(())
}

// ---- the view ---------------------------------------------------------------

/// One model of a provider profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingModel {
    pub id: String,
    pub enabled: bool,
    pub kind: ModelKind,
}

/// A provider profile as a route candidate can pick it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingProvider {
    pub name: String,
    pub kind: ProviderKind,
    /// Whether the image generator may use the profile.
    pub supports_image_generation: bool,
    pub default_model: String,
    /// The kind a candidate without a model override has.
    pub default_model_kind: ModelKind,
    pub models: Vec<BindingModel>,
    /// The speeds and Daybreak programs the profile's adapter can carry; absent: only
    /// standard and off.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::AttributeReach::is_none"
    )]
    pub attributes: crate::model_attributes::AttributeReach,
}

/// A saved candidate with the kind it resolves to (`None` when it cannot be decided).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteCandidateView {
    pub provider_profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ModelKind>,
    /// Absent means standard.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::ModelSpeed::is_default"
    )]
    pub speed: crate::model_attributes::ModelSpeed,
    /// Absent means off.
    #[serde(
        default,
        skip_serializing_if = "crate::model_attributes::DaybreakAccess::is_default"
    )]
    pub daybreak: crate::model_attributes::DaybreakAccess,
}

impl RouteCandidateView {
    /// The candidate as a command carries it.
    pub fn candidate(&self) -> RouteCandidate {
        RouteCandidate {
            provider_profile: self.provider_profile.clone(),
            model: self.model.clone(),
            auto: self.auto,
            speed: self.speed,
            daybreak: self.daybreak,
        }
    }
}

/// A saved route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteView {
    pub name: String,
    pub candidates: Vec<RouteCandidateView>,
    /// The effort levels a chain entry naming this route can pick, from the saved candidates.
    pub efforts: Vec<String>,
    /// Roles and categories (settings addresses) whose chains name the route.
    pub explicit_users: Vec<String>,
    /// Roles that reach the route only because it is named like the role.
    pub implicit_users: Vec<String>,
    /// Whether the chains of conversation roles and the compactor may use the route.
    pub fits_conversation: bool,
    /// Whether the image generator's chain may use the route.
    pub fits_image_generation: bool,
}

/// A role (by its settings address, such as `worker` or `roles.planner`) with its binding and,
/// for the roles that have them, every category the screen offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleBinding {
    pub role: String,
    pub binding: BindingValue,
    pub categories: Vec<CategoryBinding>,
}

/// Why a candidate is warned about: it is not known to accept image input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageInputStatus {
    /// Neither the model entry nor models.dev says.
    Unknown,
    /// models.dev lists no image input.
    ModelsDevNoImage,
    /// The model entry says `image_input = false`.
    SettingFalse,
}

/// One warning, as a reference into [`BindingSettingsView::routes`] of the same view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageInputWarning {
    /// Index into [`BindingSettingsView::routes`].
    pub route: u16,
    /// Index into the candidates of that route.
    pub candidate: u16,
    pub status: ImageInputStatus,
}

/// The image input of the models bound to the two roles that are given images. Each model is
/// listed at most once per binding, and only when it is not known to accept images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageInputCheck {
    /// When the models.dev data used was fetched, in unix seconds; absent: none was loaded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_fetched_at: Option<u64>,
    /// `roles.multimodal_looker`.
    pub multimodal_looker: Vec<ImageInputWarning>,
    /// The `visual` category of `worker`.
    pub visual: Vec<ImageInputWarning>,
}

impl ImageInputCheck {
    fn validate(&self, routes: &[RouteView]) -> Result<(), ValidationError> {
        for warnings in [&self.multimodal_looker, &self.visual] {
            check_count(
                "image_input.warnings",
                warnings.len(),
                MAX_IMAGE_INPUT_WARNINGS_PER_TARGET,
            )?;
            let mut seen = BTreeSet::new();
            for warning in warnings {
                let route = routes
                    .get(usize::from(warning.route))
                    .ok_or_else(|| invalid("image_input.route", "names no route of the view"))?;
                if usize::from(warning.candidate) >= route.candidates.len() {
                    return Err(invalid(
                        "image_input.candidate",
                        "names no candidate of the route",
                    ));
                }
                if !seen.insert((warning.route, warning.candidate)) {
                    return Err(invalid(
                        "image_input.warnings",
                        "a candidate is listed twice",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// One role profile of the saved file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingSettingsView {
    /// The file this was read from.
    pub revision: SettingsRevision,
    /// The profile shown (`default` for the top-level one).
    pub profile: String,
    /// Every profile, `default` first.
    pub profiles: Vec<String>,
    pub providers: Vec<BindingProvider>,
    pub routes: Vec<RouteView>,
    pub roles: Vec<RoleBinding>,
    /// Why there is nothing to edit: the lists above are then empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<SettingsProblem>,
    /// Warnings about the image input of the bound models; absent when there is none. They are
    /// sent beside the editable view and do not count against its size bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<ImageInputCheck>,
}

impl BindingSettingsView {
    /// The view of a file that cannot be edited here.
    pub fn unavailable(
        revision: SettingsRevision,
        profile: String,
        problem: SettingsProblem,
    ) -> Self {
        Self {
            revision,
            profiles: vec![profile.clone()],
            profile,
            providers: Vec::new(),
            routes: Vec::new(),
            roles: Vec::new(),
            problem: Some(problem),
            image_input: None,
        }
    }

    /// # Errors
    /// A list or text beyond its bound.
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_line("profile", &self.profile, MAX_NAME_BYTES, false)?;
        check_count("profiles", self.profiles.len(), MAX_ROLE_PROFILES)?;
        for profile in &self.profiles {
            check_line("profiles", profile, MAX_NAME_BYTES, false)?;
        }
        check_count("providers", self.providers.len(), MAX_PROVIDERS)?;
        for provider in &self.providers {
            check_line("provider.name", &provider.name, MAX_NAME_BYTES, false)?;
            check_line(
                "provider.default_model",
                &provider.default_model,
                MAX_NAME_BYTES,
                true,
            )?;
            check_count("provider.models", provider.models.len(), MAX_MODELS)?;
            for model in &provider.models {
                check_line("provider.model", &model.id, MAX_NAME_BYTES, false)?;
            }
        }
        check_count("routes", self.routes.len(), MAX_ROUTES)?;
        for route in &self.routes {
            check_line("route.name", &route.name, MAX_NAME_BYTES, false)?;
            check_count(
                "route.candidates",
                route.candidates.len(),
                MAX_ROUTE_CANDIDATES,
            )?;
            for candidate in &route.candidates {
                candidate.candidate().validate()?;
            }
            check_count("route.efforts", route.efforts.len(), MAX_EFFORTS)?;
            for effort in &route.efforts {
                check_line("route.effort", effort, MAX_REFERENCE, false)?;
            }
            for users in [&route.explicit_users, &route.implicit_users] {
                check_count("route.users", users.len(), MAX_ROUTE_USERS)?;
                for user in users {
                    check_line("route.user", user, MAX_NAME_BYTES, false)?;
                }
            }
        }
        check_count("roles", self.roles.len(), MAX_ROLES)?;
        for role in &self.roles {
            check_line("role", &role.role, MAX_NAME_BYTES, false)?;
            role.binding.validate()?;
            validate_categories(&role.categories)?;
        }
        if let Some(check) = &self.image_input {
            check.validate(&self.routes)?;
        }
        Ok(())
    }
}

// ---- commands ---------------------------------------------------------------

/// One route of a [`SaveRouting`]: a new route, or the saved route `original_name` changed
/// (and possibly renamed). A rename moves the explicit role and category chains of the same
/// profile that name it, in the same write; a role that only reaches the route by being named
/// like it is not renamed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteEdit {
    /// The saved route being edited; `None` adds a new one (a draft's temporary name is
    /// never sent here).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    pub name: String,
    pub candidates: Vec<RouteCandidate>,
}

/// Save every route of `edits` in one write: all of them are saved, or none (the file is
/// left as it was). A route of the profile that is not named is not changed, and not
/// removed; [`DeleteRoute`] removes one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveRouting {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub profile: String,
    pub edits: Vec<RouteEdit>,
}

/// Remove one saved route. The chains that name it are left as they are: the core refuses the
/// save when one of the profile still names it explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRoute {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub profile: String,
    pub name: String,
}

/// Replace one role's binding and the categories named here. A visible category of the role
/// that is not named, or named with an empty binding, is removed; categories the screens do
/// not offer are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SaveRoleBinding {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub profile: String,
    /// The role's settings address, as [`RoleBinding::role`].
    pub role: String,
    pub binding: BindingValue,
    pub categories: Vec<CategoryBinding>,
}

/// Copy the saved profile `source` under a new name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRoleProfile {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub source: String,
    pub name: String,
}

/// Delete a named profile. `default` cannot be deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRoleProfile {
    pub operation_id: OperationId,
    pub expected_revision: SettingsRevision,
    pub name: String,
}

impl RouteEdit {
    fn validate(&self) -> Result<(), ValidationError> {
        if let Some(original) = &self.original_name {
            check_line("original_name", original, MAX_NAME_BYTES, false)?;
        }
        check_line("name", &self.name, MAX_NAME_BYTES, false)?;
        check_count("candidates", self.candidates.len(), MAX_ROUTE_CANDIDATES)?;
        self.candidates
            .iter()
            .try_for_each(RouteCandidate::validate)
    }
}

impl SaveRouting {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("profile", &self.profile, MAX_NAME_BYTES, false)?;
        if self.edits.is_empty() {
            return Err(ValidationError::Empty { field: "edits" });
        }
        check_count("edits", self.edits.len(), MAX_ROUTES)?;
        self.edits.iter().try_for_each(RouteEdit::validate)
    }
}

impl DeleteRoute {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("profile", &self.profile, MAX_NAME_BYTES, false)?;
        check_line("name", &self.name, MAX_NAME_BYTES, false)
    }
}

impl SaveRoleBinding {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("profile", &self.profile, MAX_NAME_BYTES, false)?;
        check_line("role", &self.role, MAX_NAME_BYTES, false)?;
        self.binding.validate()?;
        validate_categories(&self.categories)
    }
}

impl CreateRoleProfile {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("source", &self.source, MAX_NAME_BYTES, false)?;
        check_line("name", &self.name, MAX_NAME_BYTES, false)
    }
}

impl DeleteRoleProfile {
    pub(super) fn validate(&self) -> Result<(), ValidationError> {
        check_line("name", &self.name, MAX_NAME_BYTES, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op() -> OperationId {
        OperationId::new("op").unwrap()
    }

    fn revision() -> SettingsRevision {
        SettingsRevision::from_bytes(&[3; 32])
    }

    fn temperature(text: &str) -> GenerationOverrides {
        GenerationOverrides {
            temperature: Some(text.into()),
            max_tokens: None,
        }
    }

    /// Unset, zero, a fraction and the top of the range are four different values; a
    /// number that is not finite or is out of range is refused.
    #[test]
    fn a_temperature_is_a_bounded_decimal_text_and_unset_is_not_zero() {
        let value = |generation: &GenerationOverrides| generation.temperature_value().unwrap();
        assert_eq!(value(&GenerationOverrides::default()), None);
        assert_eq!(value(&temperature("0")), Some(0.0));
        assert_eq!(value(&temperature("0.35")), Some(0.35));
        assert_eq!(value(&temperature("2")), Some(2.0));
        for refused in [
            "2.0001", "-0.1", "NaN", "inf", "-inf", "1e999", "", " 1", "abc",
        ] {
            assert!(
                temperature(refused).temperature_value().is_err(),
                "{refused:?}"
            );
        }
        assert!(
            temperature(&"1".repeat(MAX_TEMPERATURE_BYTES + 1))
                .temperature_value()
                .is_err()
        );
        let wire = serde_json::to_value(GenerationOverrides::default()).unwrap();
        // A value the plain text cannot hold in the bound is written in the exponent form, and
        // every finite value of the range reads back as the number it was.
        for number in [0.0, 0.35, 2.0, 1e-50, 1.5e-300, 5e-324, 0.1 + 0.2] {
            let text = GenerationOverrides::temperature_text(number);
            assert!(text.len() <= MAX_TEMPERATURE_BYTES, "{text}");
            assert_eq!(value(&temperature(&text)), Some(number), "{text}");
        }
        assert_eq!(GenerationOverrides::temperature_text(0.35), "0.35");
        assert_eq!(GenerationOverrides::temperature_text(1e-50), "1e-50");
        assert_eq!(wire, serde_json::json!({}));
        let zero = serde_json::to_value(temperature("0")).unwrap();
        assert_eq!(zero, serde_json::json!({ "temperature": "0" }));
        assert_ne!(wire, zero);
        assert!(
            GenerationOverrides {
                temperature: None,
                max_tokens: Some(0),
            }
            .validate()
            .is_err()
        );
    }

    fn edit(name: &str, candidates: usize) -> RouteEdit {
        RouteEdit {
            original_name: None,
            name: name.into(),
            candidates: (0..candidates)
                .map(|_| RouteCandidate {
                    provider_profile: "local".into(),
                    model: None,
                    auto: false,
                    daybreak: Default::default(),
                    speed: Default::default(),
                })
                .collect(),
        }
    }

    fn routing(edits: Vec<RouteEdit>) -> SaveRouting {
        SaveRouting {
            operation_id: op(),
            expected_revision: revision(),
            profile: "default".into(),
            edits,
        }
    }

    fn route(candidates: usize) -> SaveRouting {
        routing(vec![edit("fast", candidates)])
    }

    #[test]
    fn counts_and_texts_are_bounded_at_the_edge() {
        assert!(route(MAX_ROUTE_CANDIDATES).validate().is_ok());
        assert!(route(MAX_ROUTE_CANDIDATES + 1).validate().is_err());
        let mut long = route(1);
        long.edits[0].name = "n".repeat(MAX_NAME_BYTES);
        assert!(long.validate().is_ok());
        long.edits[0].name.push('n');
        assert!(long.validate().is_err());
        let mut control = route(1);
        control.edits[0].candidates[0].model = Some("a\nb".into());
        assert!(control.validate().is_err());
        let mut chain = BindingValue {
            models: vec![ChainEntry {
                when_unavailable: Default::default(),
                preset: None,
                route: "fast".into(),
                reasoning_effort: None,
            }],
            ..BindingValue::default()
        };
        chain.models = vec![chain.models[0].clone(); MAX_CHAIN_ENTRIES];
        assert!(chain.validate().is_ok());
        chain.models.push(chain.models[0].clone());
        assert!(chain.validate().is_err());
    }

    // Given: batches of one route, of the most routes, of none and of one too many
    // Then: an empty batch and one over the bound are refused, and a batch of many routes
    //       round-trips with the routes in their order
    #[test]
    fn a_batch_is_never_empty_and_is_bounded_in_its_routes() {
        let edits = |count: usize| (0..count).map(|n| edit(&format!("r{n}"), 1)).collect();
        assert!(routing(edits(1)).validate().is_ok());
        assert!(routing(edits(MAX_ROUTES)).validate().is_ok());
        assert!(matches!(
            routing(Vec::new()).validate(),
            Err(ValidationError::Empty { field: "edits" })
        ));
        assert!(routing(edits(MAX_ROUTES + 1)).validate().is_err());
        let mut batch = routing(vec![edit("added", 2), edit("renamed", 1)]);
        batch.edits[1].original_name = Some("old".into());
        let wire = serde_json::to_value(&batch).unwrap();
        assert_eq!(wire["edits"][0].get("original_name"), None);
        assert_eq!(wire["edits"][1]["original_name"], "old");
        assert_eq!(serde_json::from_value::<SaveRouting>(wire).unwrap(), batch);
    }

    /// A payload that smuggles a TOML fragment, a secret or a restart target is a payload with
    /// a field these commands do not have.
    #[test]
    fn a_field_the_commands_do_not_have_is_refused() {
        let wire = serde_json::json!({
            "operation_id": "op",
            "expected_revision": "03".repeat(32),
            "profile": "default",
            "edits": [],
            "toml": "[core.restart.targets.x]\npath = \"/bin/sh\"",
        });
        assert!(serde_json::from_value::<SaveRouting>(wire).is_err());
        let wire = serde_json::json!({ "name": "fast", "candidates": [], "toml": "x" });
        assert!(serde_json::from_value::<RouteEdit>(wire).is_err());
        let wire = serde_json::json!({ "route": "fast", "api_key": "secret" });
        assert!(serde_json::from_value::<ChainEntry>(wire).is_err());
    }

    #[test]
    fn a_view_round_trips_and_its_lists_are_bounded() {
        let view = BindingSettingsView {
            revision: revision(),
            profile: "default".into(),
            profiles: vec!["default".into(), "cheap".into()],
            providers: vec![BindingProvider {
                name: "local".into(),
                kind: ProviderKind::OpenaiCompatible,
                supports_image_generation: false,
                default_model: "m".into(),
                default_model_kind: ModelKind::Chat,
                models: vec![BindingModel {
                    id: "m".into(),
                    enabled: true,
                    kind: ModelKind::Chat,
                }],
                attributes: Default::default(),
            }],
            routes: vec![RouteView {
                name: "fast".into(),
                candidates: vec![RouteCandidateView {
                    provider_profile: "local".into(),
                    model: Some("m".into()),
                    auto: true,
                    kind: Some(ModelKind::Chat),
                    daybreak: Default::default(),
                    speed: Default::default(),
                }],
                efforts: vec!["high".into()],
                explicit_users: vec!["worker".into()],
                implicit_users: vec![],
                fits_conversation: true,
                fits_image_generation: false,
            }],
            roles: vec![RoleBinding {
                role: "worker".into(),
                binding: BindingValue::default(),
                categories: vec![],
            }],
            problem: None,
            image_input: None,
        };
        let wire = serde_json::to_value(&view).unwrap();
        assert_eq!(
            serde_json::from_value::<BindingSettingsView>(wire).unwrap(),
            view
        );
        view.validate().unwrap();
        let mut many = view.clone();
        many.routes = vec![view.routes[0].clone(); MAX_ROUTES + 1];
        assert!(many.validate().is_err());
        let unavailable = BindingSettingsView::unavailable(
            revision(),
            "default".into(),
            SettingsProblem::DocumentTooLarge,
        );
        unavailable.validate().unwrap();
        assert!(unavailable.routes.is_empty() && unavailable.roles.is_empty());
    }

    #[test]
    fn image_input_warnings_round_trip_and_point_only_into_the_view() {
        // 17 routes of 32 candidates: more references than one binding can hold.
        let candidate = RouteCandidateView {
            provider_profile: "local".into(),
            model: None,
            auto: false,
            kind: None,
            speed: Default::default(),
            daybreak: Default::default(),
        };
        let route = RouteView {
            name: "fast".into(),
            candidates: vec![candidate; MAX_ROUTE_CANDIDATES],
            efforts: Vec::new(),
            explicit_users: Vec::new(),
            implicit_users: Vec::new(),
            fits_conversation: true,
            fits_image_generation: false,
        };
        let mut view = BindingSettingsView::unavailable(
            revision(),
            "default".into(),
            SettingsProblem::InvalidConfig,
        );
        view.problem = None;
        view.routes = vec![route; MAX_CHAIN_ENTRIES + 1];

        // A view without the field, as it is sent when there is nothing to warn about.
        let without = serde_json::to_value(&view).unwrap();
        assert!(without.get("image_input").is_none());
        assert_eq!(
            serde_json::from_value::<BindingSettingsView>(without).unwrap(),
            view
        );

        let warnings = |count: usize| -> Vec<ImageInputWarning> {
            (0..count)
                .map(|index| ImageInputWarning {
                    route: u16::try_from(index / MAX_ROUTE_CANDIDATES).unwrap(),
                    candidate: u16::try_from(index % MAX_ROUTE_CANDIDATES).unwrap(),
                    status: ImageInputStatus::Unknown,
                })
                .collect()
        };
        let with = |multimodal_looker, visual| {
            let mut view = view.clone();
            view.image_input = Some(ImageInputCheck {
                catalog_fetched_at: Some(1),
                multimodal_looker,
                visual,
            });
            view
        };
        let full = with(
            warnings(MAX_IMAGE_INPUT_WARNINGS_PER_TARGET),
            warnings(MAX_IMAGE_INPUT_WARNINGS_PER_TARGET),
        );
        full.validate().unwrap();
        let wire = serde_json::to_value(&full).unwrap();
        assert_eq!(wire["image_input"]["visual"][0]["status"], "unknown");
        assert_eq!(
            serde_json::from_value::<BindingSettingsView>(wire).unwrap(),
            full
        );

        let at = |route, candidate| ImageInputWarning {
            route,
            candidate,
            status: ImageInputStatus::SettingFalse,
        };
        let routes = u16::try_from(view.routes.len()).unwrap();
        let candidates = u16::try_from(MAX_ROUTE_CANDIDATES).unwrap();
        for refused in [
            warnings(MAX_IMAGE_INPUT_WARNINGS_PER_TARGET + 1),
            vec![at(routes, 0)],
            vec![at(0, candidates)],
            vec![at(0, 0), at(0, 0)],
        ] {
            assert!(with(refused.clone(), Vec::new()).validate().is_err());
            assert!(with(Vec::new(), refused).validate().is_err());
        }
    }
}
