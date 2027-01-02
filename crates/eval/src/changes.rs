//! What a candidate changes compared with the baseline, and whether the
//! comparison is valid, decided from the two configurations alone: no replay
//! and no provider request is needed (ADR 0036 §9).
//!
//! `swapped_roles` stays the record of role binding differences. Tool
//! description differences are recorded here, so a description-only candidate
//! is never described as a model swap.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use config::Config;
use config::agent_categories::{CategoryId, public_worker_categories};
use runtime::Role;
use runtime::tool_descriptions::BuiltinCatalog;
use serde::{Deserialize, Serialize};
use storage::eval_sample::sha256_hex;

use crate::pins::{self, Inputs};
use crate::roles::{self, ModelRef};

/// One tool's description for one exact model, baseline against candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDescriptionChange {
    pub profile: String,
    /// The route model ID the description is selected by.
    pub route_model_id: String,
    pub tool: String,
    /// SHA-256 of the description each side sends: its override, or else the
    /// build's own text.
    pub baseline_hash: String,
    pub candidate_hash: String,
}

/// One role's or category's prompt body, baseline against candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptChange {
    /// `role:<config key>` or `category:<name>`.
    pub target: String,
    /// `inline`, or `file:<path below the prompt directory>`.
    pub source: String,
    /// SHA-256 of the body each side sends.
    pub baseline_hash: String,
    pub candidate_hash: String,
    /// The models that are sent the body on each side.
    pub baseline_models: Vec<ModelRef>,
    pub candidate_models: Vec<ModelRef>,
}

/// The prompt changes, with a hash of all the prompt texts each side resolved to
/// when they were derived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptDiff {
    pub changes: Vec<PromptChange>,
    pub baseline_sources_hash: String,
    pub candidate_sources_hash: String,
}

impl PromptDiff {
    /// The side whose pinned prompt texts are not those this was derived from.
    pub fn stale_side(&self, inputs: &Inputs) -> Option<&'static str> {
        if inputs.baseline_prompts_hash != self.baseline_sources_hash {
            Some("baseline")
        } else if inputs.candidate_prompts_hash.as_ref() != Some(&self.candidate_sources_hash) {
            Some("candidate")
        } else {
            None
        }
    }
}

/// The prompt bodies a candidate replaces; `None` when it carries no
/// `[eval_candidate]` table. A body equal to the baseline's is not a change.
/// Blocking: reads presets.
///
/// # Errors
/// A preset cannot be resolved.
pub fn prompt_changes(
    baseline: &Config,
    candidate: &Config,
    user_config_dir: Option<&Path>,
) -> Result<Option<PromptDiff>, String> {
    let Some(eval_candidate) = &candidate.eval_candidate else {
        return Ok(None);
    };
    let resolve = |config| {
        config::resolve_prompt_sources(config, user_config_dir).map_err(|error| error.to_string())
    };
    let (before, after) = (resolve(baseline)?, resolve(candidate)?);
    let overrides = &eval_candidate.prompts;
    let mut changes = Vec::new();
    for (role, body) in &overrides.roles {
        let key = config::role_baseline_key(role);
        let address = roles::address(role).ok_or_else(|| format!("unknown role `{role}`"))?;
        changes.extend(prompt_change(
            format!("role:{role}"),
            body,
            before.role_baselines.get(&key),
            || {
                Ok((
                    role_prompt_models(baseline, address),
                    role_prompt_models(candidate, address),
                ))
            },
        )?);
    }
    for (category, body) in &overrides.categories {
        let owner = CategoryId::parse(category)
            .ok_or_else(|| format!("unknown category `{category}`"))?
            .role();
        changes.extend(prompt_change(
            format!("category:{category}"),
            body,
            before.category_overlays.get(category),
            || {
                Ok((
                    category_models(baseline, owner, category)?,
                    category_models(candidate, owner, category)?,
                ))
            },
        )?);
    }
    Ok(Some(PromptDiff {
        changes,
        baseline_sources_hash: pins::sources_hash(&before),
        candidate_sources_hash: pins::sources_hash(&after),
    }))
}

fn prompt_change(
    target: String,
    body: &config::PromptBody,
    baseline: Option<&String>,
    models: impl FnOnce() -> Result<(Vec<ModelRef>, Vec<ModelRef>), String>,
) -> Result<Option<PromptChange>, String> {
    let baseline = baseline.ok_or_else(|| format!("`{target}` has no prompt to replace"))?;
    let baseline_hash = sha256_hex(baseline.as_bytes());
    if baseline_hash == body.sha256 {
        return Ok(None);
    }
    let (baseline_models, candidate_models) = models()?;
    Ok(Some(PromptChange {
        target,
        source: match &body.source {
            config::PromptSource::Inline => "inline".into(),
            config::PromptSource::File { relative } => format!("file:{}", relative.display()),
        },
        baseline_hash,
        candidate_hash: body.sha256.clone(),
        baseline_models,
        candidate_models,
    }))
}

/// The models that are sent a role's baseline prompt. A final review runs the
/// Reviewer on the Worker's review chain instead of its own binding.
fn role_prompt_models(config: &Config, address: &str) -> Vec<ModelRef> {
    let mut models = roles::role_models(config, address);
    if address == "reviewer" {
        let categories = public_worker_categories().map(|category| Some(category.id.as_str()));
        for category in std::iter::once(None).chain(categories) {
            let (chain, _) = config.agents.worker.review_chain(category);
            models.extend(roles::chain_entry_models(config, chain));
        }
        roles::sort_models(&mut models);
    }
    models
}

fn category_models(config: &Config, owner: &str, category: &str) -> Result<Vec<ModelRef>, String> {
    let binding = config
        .agents
        .binding_for(owner, Some(category))
        .map_err(|error| error.to_string())?;
    Ok(roles::chain_entry_models(config, &binding.models))
}

/// The role address a changed prompt is sent to, and its category when the
/// target is one.
pub(crate) fn prompt_target(target: &str) -> Option<(&'static str, Option<CategoryId>)> {
    match target.split_once(':')? {
        ("role", role) => Some((roles::address(role)?, None)),
        ("category", name) => {
            let category = CategoryId::parse(name)?;
            Some((roles::address(category.role())?, Some(category)))
        }
        _ => None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Changes {
    /// Role addresses whose binding, categories, routes or presets differ;
    /// the details are the manifest's `swapped_roles`.
    #[serde(default)]
    pub bindings: Vec<String>,
    #[serde(default)]
    pub tool_descriptions: Vec<ToolDescriptionChange>,
    /// Replaced prompt bodies. Left out when empty, so that earlier records and
    /// judge payloads stay as they were.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub prompts: Vec<PromptChange>,
    /// Roles the differences can reach: the swapped roles, the roles that use a
    /// model whose description changed and can see the changed tool, and the
    /// roles that are sent a replaced prompt.
    #[serde(default)]
    pub affected_roles: Vec<String>,
}

const NO_CHANGE: &str = "the candidate changes nothing: no role binding, route or preset differs, \
no tool description it sets differs from the baseline's and no prompt it sets differs, so both \
configurations would be the same; with a role_profile active, change role_profiles.<name>";

/// Compare the two configurations and refuse an invalid comparison.
///
/// # Errors
/// - the candidate changes nothing the baseline does not already have
/// - it sets a description for a tool that is not a fixed builtin (the
///   `run_js` description, team, MCP and host tools cannot be changed)
/// - it changes a role's model together with a description, so a difference
///   could not be told apart
/// - a changed description reaches no role: no role uses that model or can
///   see that tool
/// - a description-only comparison cannot attribute outcomes if the model's
///   edit interface omits that tool (see [`description_delivered`])
pub fn derive(
    baseline: &Config,
    candidate: &Config,
    catalog: &BuiltinCatalog,
    prompts: Option<&PromptDiff>,
) -> Result<Changes, String> {
    let swapped = roles::swapped_roles(baseline, candidate);
    let descriptions = description_changes(baseline, candidate, catalog)?;
    let prompts = prompts.map(|diff| diff.changes.clone()).unwrap_or_default();
    if swapped.is_empty() && descriptions.is_empty() && prompts.is_empty() {
        return Err(NO_CHANGE.into());
    }
    let mut affected: BTreeSet<String> = swapped.iter().map(|role| role.role.clone()).collect();
    affected.extend(
        prompts
            .iter()
            .filter_map(|change| prompt_target(&change.target))
            .map(|(address, _)| address.to_owned()),
    );
    if !descriptions.is_empty() {
        if let Some(role) = swapped.iter().find(|role| {
            roles::model_settings(baseline, &role.role)
                != roles::model_settings(candidate, &role.role)
        }) {
            return Err(format!(
                "the candidate changes the model settings of {} together with tool descriptions; \
                 compare one at a time, so a difference has one cause",
                role.role
            ));
        }
        for change in &descriptions {
            let reached = reached_roles(candidate, catalog, change);
            if reached.is_empty() {
                if !description_delivered(
                    candidate,
                    catalog,
                    &change.profile,
                    &change.route_model_id,
                    &change.tool,
                ) {
                    return Err(format!(
                        "the description of `{}` for {}/{} is never sent to that model: its edit \
                         interface does not carry that tool (`edit` and `write` are sent only \
                         with the edit interface)",
                        change.tool, change.profile, change.route_model_id
                    ));
                }
                return Err(format!(
                    "the description of `{}` for {}/{} reaches no role: no role's chain uses \
                     that model, or none of them can see that tool",
                    change.tool, change.profile, change.route_model_id
                ));
            }
            affected.extend(reached);
        }
    }
    Ok(Changes {
        bindings: swapped.into_iter().map(|role| role.role).collect(),
        tool_descriptions: descriptions,
        prompts,
        affected_roles: affected.into_iter().collect(),
    })
}

fn description_changes(
    baseline: &Config,
    candidate: &Config,
    catalog: &BuiltinCatalog,
) -> Result<Vec<ToolDescriptionChange>, String> {
    let overrides = |config: &Config| -> BTreeMap<(String, String, String), String> {
        config
            .model_tool_descriptions
            .iter()
            .flat_map(|(profile, models)| {
                models.iter().flat_map(move |(model, tools)| {
                    tools.iter().map(move |(tool, text)| {
                        ((profile.clone(), model.clone(), tool.clone()), text.clone())
                    })
                })
            })
            .collect()
    };
    let (before, after) = (overrides(baseline), overrides(candidate));
    let keys: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let mut changes = Vec::new();
    for key in keys {
        let (old, new) = (before.get(key), after.get(key));
        if old == new {
            continue;
        }
        let (profile, model, tool) = key;
        let default = |config: &Config| {
            config.providers.get(profile).and_then(|provider| {
                let protocol = match provider.api_protocol {
                    config::types::provider::ApiProtocolConfig::AnthropicMessages => {
                        model::ApiProtocol::AnthropicMessages
                    }
                    config::types::provider::ApiProtocolConfig::OpenAiResponses => {
                        model::ApiProtocol::OpenAiResponses
                    }
                    config::types::provider::ApiProtocolConfig::OpenAiCompletions => {
                        model::ApiProtocol::OpenAiCompletions
                    }
                    config::types::provider::ApiProtocolConfig::OpenAiCodexResponses => {
                        model::ApiProtocol::OpenAiCodexResponses
                    }
                    config::types::provider::ApiProtocolConfig::CursorAgent => {
                        model::ApiProtocol::CursorAgent
                    }
                };
                catalog.default_wire_description(protocol, tool)
            })
        };
        let (Some(baseline_default), Some(candidate_default)) =
            (default(baseline), default(candidate))
        else {
            return Err(format!(
                "`{tool}` ({profile}/{model}) is not a fixed builtin tool, so its description \
                 cannot be changed; the run_js description, MCP tools and host tools \
                 are not accepted"
            ));
        };
        let (baseline_hash, candidate_hash) = (
            sha256_hex(
                old.map_or(baseline_default.as_str(), String::as_str)
                    .as_bytes(),
            ),
            sha256_hex(
                new.map_or(candidate_default.as_str(), String::as_str)
                    .as_bytes(),
            ),
        );
        if baseline_hash == candidate_hash {
            continue;
        }
        changes.push(ToolDescriptionChange {
            profile: profile.clone(),
            route_model_id: model.clone(),
            tool: tool.clone(),
            baseline_hash,
            candidate_hash,
        });
    }
    Ok(changes)
}

const DESCRIBABLE_ROLES: [Role; 9] = [
    Role::Orchestrator,
    Role::Explorer,
    Role::Worker,
    Role::Reviewer,
    Role::WebResearcher,
    Role::Planner,
    Role::Advisor,
    Role::MultimodalLooker,
    Role::Evaluator,
];

fn runtime_role(address: &str) -> Option<Role> {
    let key = address.trim_start_matches("roles.").replace('_', "");
    DESCRIBABLE_ROLES
        .into_iter()
        .find(|role| role.name().eq_ignore_ascii_case(&key))
}

/// Whether the description of `tool` for `profile`/`model` is sent to the
/// model at all, by the edit interface `config` gives that model. An unknown
/// profile delivers nothing.
pub(crate) fn description_delivered(
    config: &Config,
    catalog: &BuiltinCatalog,
    profile: &str,
    model: &str,
    tool: &str,
) -> bool {
    config.providers.get(profile).is_some_and(|provider| {
        catalog.description_reaches_wire(tool, provider.edit_tool_for(model))
    })
}

/// The role addresses whose chains use the changed description's exact model,
/// that can be offered the tool and to whose wire the description is sent.
fn reached_roles(
    config: &Config,
    catalog: &BuiltinCatalog,
    change: &ToolDescriptionChange,
) -> Vec<String> {
    roles::ROLES
        .iter()
        .filter(|address| {
            description_delivered(
                config,
                catalog,
                &change.profile,
                &change.route_model_id,
                &change.tool,
            ) && runtime_role(address).is_some_and(|role| catalog.visible_to(role, &change.tool))
                && roles::role_models(config, address).iter().any(|model| {
                    model.profile == change.profile && model.model == change.route_model_id
                })
        })
        .map(|address| (*address).to_owned())
        .collect()
}

#[cfg(test)]
mod tests;
