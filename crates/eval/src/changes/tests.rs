use config::RouteCandidateConfig;
use config::{ChainEntryConfig, ProviderProfileConfig, ProviderTypeConfig, RoleBindingConfig};

use super::*;
use crate::pins;

fn route(model: &str) -> Vec<RouteCandidateConfig> {
    vec![RouteCandidateConfig {
        profile: "p".into(),
        model: Some(model.into()),
        auto: false,
        daybreak: Default::default(),
        speed: Default::default(),
    }]
}

/// The worker talks to `m`, the explorer to `m3`.
fn baseline() -> Config {
    let mut config = Config::default();
    config.providers.insert(
        "p".into(),
        ProviderProfileConfig {
            provider_type: ProviderTypeConfig::OpenAi,
            default_model: "m".into(),
            ..ProviderProfileConfig::default()
        },
    );
    for (name, model) in [("fast", "m"), ("scout", "m3"), ("other", "m2")] {
        config.routing.routes.insert(name.into(), route(model));
    }
    for (role, route) in [
        (&mut config.agents.worker.base, "fast"),
        (&mut config.agents.explorer, "scout"),
    ] {
        *role = RoleBindingConfig {
            models: vec![ChainEntryConfig::route(route)],
            ..RoleBindingConfig::default()
        };
    }
    config
}

fn with_description(mut config: Config, model: &str, tool: &str, text: &str) -> Config {
    config
        .model_tool_descriptions
        .entry("p".into())
        .or_default()
        .entry(model.into())
        .or_default()
        .insert(tool.into(), text.into());
    config
}

fn catalog() -> BuiltinCatalog {
    BuiltinCatalog::for_evaluation().unwrap()
}

#[test]
fn a_description_only_candidate_is_recorded_as_a_description_change_not_a_binding_swap() {
    // Given: a candidate that only rewrites `read` for the model the worker uses.
    let baseline = baseline();
    let candidate = with_description(baseline.clone(), "m", "read", "Read a file, briefly.");

    // When: the changes are derived.
    let changes = derive(&baseline, &candidate, &catalog(), None).unwrap();

    // Then: no binding differs, the description is recorded with both sides' hashes, and
    // only the roles that use that model and can see the tool are affected.
    assert!(changes.bindings.is_empty());
    assert_eq!(changes.affected_roles, ["worker"]);
    let [change] = changes.tool_descriptions.as_slice() else {
        panic!("one description change: {changes:?}");
    };
    assert_eq!(
        (change.profile.as_str(), change.route_model_id.as_str()),
        ("p", "m")
    );
    assert_eq!(change.tool, "read");
    assert_eq!(
        change.candidate_hash,
        sha256_hex("Read a file, briefly.".as_bytes())
    );
    let built_in = catalog().descriptions()["read"].clone();
    assert_eq!(change.baseline_hash, sha256_hex(built_in.as_bytes()));
    assert!(roles::swapped_roles(&baseline, &candidate).is_empty());
}

#[test]
fn a_binding_only_candidate_is_accepted_and_names_the_roles_it_swaps() {
    // Given: a candidate that moves the worker to another route.
    let baseline = baseline();
    let mut candidate = baseline.clone();
    candidate.agents.worker.base.models = vec![ChainEntryConfig::route("other")];

    // When: it is accepted.
    let changes = derive(&baseline, &candidate, &catalog(), None).unwrap();

    // Then: the binding difference is recorded and no description is.
    assert_eq!(changes.bindings, ["worker"]);
    assert_eq!(changes.affected_roles, ["worker"]);
    assert!(changes.tool_descriptions.is_empty());
}

#[test]
fn a_candidate_that_changes_nothing_is_refused() {
    // Given: a candidate equal to the baseline, and one whose override is the build's own text.
    let baseline = baseline();
    let built_in = catalog().descriptions()["read"].clone();
    let same_text = with_description(baseline.clone(), "m", "read", &built_in);

    // When / Then: neither changes anything effective.
    for candidate in [baseline.clone(), same_text] {
        let refused = derive(&baseline, &candidate, &catalog(), None).unwrap_err();
        assert!(refused.contains("changes nothing"), "{refused}");
    }
}

#[test]
fn an_apply_patch_override_equal_to_the_responses_wire_default_is_refused() {
    use config::EditToolConfig::ApplyPatch;
    use config::types::provider::ApiProtocolConfig;

    let mut baseline = with_edit_tool(baseline(), ApplyPatch);
    baseline.providers.get_mut("p").unwrap().api_protocol = ApiProtocolConfig::OpenAiResponses;
    let wire_default = catalog()
        .default_wire_description(model::ApiProtocol::OpenAiResponses, "apply_patch")
        .unwrap();
    let candidate = with_description(baseline.clone(), "m", "apply_patch", &wire_default);

    let refused = derive(&baseline, &candidate, &catalog(), None).unwrap_err();
    assert!(refused.contains("changes nothing"), "{refused}");
}

#[test]
fn only_fixed_builtin_tools_can_have_their_description_changed() {
    // Given: descriptions for the run_js tool, a retired tool and an unknown name.
    let baseline = baseline();
    for tool in [
        "run_js",
        "task_claim",
        "mcp__server__search",
        "no_such_tool",
    ] {
        let candidate = with_description(baseline.clone(), "m", tool, "x");

        // When / Then: each is refused by name.
        let refused = derive(&baseline, &candidate, &catalog(), None).unwrap_err();
        assert!(
            refused.contains(&format!("`{tool}`")) && refused.contains("not a fixed builtin"),
            "{refused}"
        );
    }
}

#[test]
fn a_description_for_a_model_no_role_uses_or_a_tool_it_cannot_see_reaches_nobody() {
    // Given: an override for a model no chain names, and one for a tool the
    // read-only explorer, the only user of its model, is never offered.
    let baseline = baseline();
    let unused = with_description(baseline.clone(), "unused-model", "read", "x");
    let invisible = with_description(baseline.clone(), "m3", "write", "x");

    // When / Then: both are refused rather than run as a comparison of nothing.
    for candidate in [unused, invisible] {
        let refused = derive(&baseline, &candidate, &catalog(), None).unwrap_err();
        assert!(refused.contains("reaches no role"), "{refused}");
    }
}

/// The baseline, with the edit interface the provider profile `p` gives its models.
fn with_edit_tool(mut config: Config, edit_tool: config::EditToolConfig) -> Config {
    config.providers.get_mut("p").unwrap().edit_tool = Some(edit_tool);
    config
}

#[test]
fn a_description_the_models_edit_interface_never_sends_is_refused_before_any_request() {
    use config::EditToolConfig::{ApplyPatch, Edit};

    for (edit_tool, tool) in [
        (ApplyPatch, "write"),
        (ApplyPatch, "edit"),
        (Edit, "apply_patch"),
    ] {
        let baseline = with_edit_tool(baseline(), edit_tool);
        let candidate = with_description(baseline.clone(), "m", tool, "x");

        // When / Then: the comparison is refused and says why, not as "no role".
        let refused = derive(&baseline, &candidate, &catalog(), None).unwrap_err();
        assert!(
            refused.contains(&format!("`{tool}`")) && refused.contains("never sent"),
            "{edit_tool:?} {tool}: {refused}"
        );
    }
}

#[test]
fn a_description_of_the_tool_the_models_edit_interface_sends_is_accepted() {
    use config::EditToolConfig::{ApplyPatch, Edit};

    // Given: the edit interface and its own tool, and apply-patch with a tool it keeps.
    for (edit_tool, tool) in [
        (Edit, "edit"),
        (Edit, "write"),
        (ApplyPatch, "read"),
        (ApplyPatch, "apply_patch"),
    ] {
        let baseline = with_edit_tool(baseline(), edit_tool);
        let candidate = with_description(baseline.clone(), "m", tool, "x");

        // When / Then: the description is a change that reaches the worker.
        let changes = derive(&baseline, &candidate, &catalog(), None).unwrap();
        assert_eq!(changes.affected_roles, ["worker"], "{edit_tool:?} {tool}");
    }
}

#[test]
fn a_model_change_together_with_a_description_change_is_not_a_description_comparison() {
    // Given: a candidate that moves the worker to another model and rewrites `read` for the old one.
    let baseline = baseline();
    let mut candidate = with_description(baseline.clone(), "m", "read", "x");
    candidate.agents.worker.base.models = vec![ChainEntryConfig::route("other")];

    // When / Then: it is refused because a difference could not be told apart.
    let refused = derive(&baseline, &candidate, &catalog(), None).unwrap_err();
    assert!(
        refused.contains("together with tool descriptions"),
        "{refused}"
    );
}

#[test]
fn a_preset_only_swap_has_the_same_model_settings_on_both_sides() {
    // Given: two configurations that differ only in the worker's preset name.
    let baseline = baseline();
    let mut candidate = baseline.clone();
    candidate.agents.worker.base.preset = Some("terse".into());

    // When / Then: their model settings are equal, while a route change is not.
    assert_eq!(
        roles::model_settings(&baseline, "worker"),
        roles::model_settings(&candidate, "worker")
    );
    candidate.agents.worker.base.models = vec![ChainEntryConfig::with_effort("fast", "high")];
    assert_ne!(
        roles::model_settings(&baseline, "worker"),
        roles::model_settings(&candidate, "worker")
    );
}

fn with_prompts(mut config: Config, roles: &[(&str, &str)], categories: &[(&str, &str)]) -> Config {
    let bodies = |entries: &[(&str, &str)]| {
        entries
            .iter()
            .map(|(name, text)| {
                (
                    (*name).to_owned(),
                    config::PromptBody::new((*text).to_owned(), config::PromptSource::Inline),
                )
            })
            .collect()
    };
    config.eval_candidate = Some(std::sync::Arc::new(config::EvalCandidate {
        prompts: config::PromptOverrides {
            roles: bodies(roles),
            categories: bodies(categories),
        },
    }));
    config
}

fn derived(baseline: &Config, candidate: &Config) -> Result<Changes, String> {
    let diff = prompt_changes(baseline, candidate, None).unwrap();
    derive(baseline, candidate, &catalog(), diff.as_ref())
}

#[test]
fn a_prompt_only_candidate_is_a_change_with_the_models_that_are_sent_it() {
    // Given: a worker role prompt and a category prompt, the category bound to its own
    // route.
    let mut baseline = baseline();
    baseline.agents.worker.categories.insert(
        "quick".into(),
        config::WorkerCategoryBindingConfig {
            binding: config::CategoryBindingConfig {
                models: vec![ChainEntryConfig::route("other")],
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let candidate = with_prompts(
        baseline.clone(),
        &[("explorer", "explore differently")],
        &[("quick", "be quicker")],
    );

    // When: the changes are derived.
    let changes = derived(&baseline, &candidate).unwrap();

    // Then: no role is swapped; each entry names its models, and the owner roles are
    // affected.
    assert!(changes.bindings.is_empty());
    assert!(changes.tool_descriptions.is_empty());
    assert_eq!(changes.affected_roles, ["explorer", "worker"]);
    let [role, category] = changes.prompts.as_slice() else {
        panic!("two prompt changes: {changes:?}");
    };
    assert_eq!(role.target, "role:explorer");
    assert_eq!(role.source, "inline");
    assert_eq!(role.candidate_hash, sha256_hex(b"explore differently"));
    assert_eq!(
        role.baseline_models,
        roles::role_models(&baseline, "explorer")
    );
    assert_eq!(category.target, "category:quick");
    assert_eq!(
        category
            .candidate_models
            .iter()
            .map(|model| model.model.as_str())
            .collect::<Vec<_>>(),
        ["m2"]
    );
}

#[test]
fn a_body_equal_to_the_baselines_is_not_a_change() {
    // Given: a candidate whose only prompt is the text the baseline already resolves.
    let baseline = baseline();
    let current = config::resolve_prompt_sources(&baseline, None)
        .unwrap()
        .role_baselines["worker"]
        .clone();
    let candidate = with_prompts(baseline.clone(), &[("worker", &current)], &[]);

    // Then: it is compared, finds nothing and is refused as changing nothing.
    let diff = prompt_changes(&baseline, &candidate, None)
        .unwrap()
        .unwrap();
    assert!(diff.changes.is_empty());
    let refused = derived(&baseline, &candidate).unwrap_err();
    assert!(refused.contains("changes nothing"), "{refused}");
}

#[test]
fn only_a_candidate_with_the_section_is_compared_against_the_pinned_texts() {
    // Given: a baseline, a candidate without the section and one whose body is unchanged.
    let baseline = baseline();
    assert!(
        prompt_changes(&baseline, &baseline, None)
            .unwrap()
            .is_none()
    );
    let candidate = with_prompts(baseline.clone(), &[], &[]);
    let diff = prompt_changes(&baseline, &candidate, None)
        .unwrap()
        .unwrap();
    let inputs = |config: &Config| {
        pins::collect_from(None, None, None, None, &baseline, Some(config)).unwrap()
    };

    // Then: an empty difference still matches the inputs it was made from, and each side's
    // own mismatch is named.
    let pinned = inputs(&candidate);
    assert_eq!(diff.stale_side(&pinned), None);
    let mut moved = pinned.clone();
    moved.baseline_prompts_hash = "edited".into();
    assert_eq!(diff.stale_side(&moved), Some("baseline"));
    let mut moved = pinned;
    moved.candidate_prompts_hash = Some("edited".into());
    assert_eq!(diff.stale_side(&moved), Some("candidate"));
}

#[test]
fn the_reviewer_prompt_also_reaches_the_final_review_chains() {
    // Given: a reviewer bound to `m`, with final reviews of the base and of one public
    // category on other models.
    let mut baseline = baseline();
    baseline.agents.reviewer.base.models = vec![ChainEntryConfig::route("fast")];
    baseline.agents.worker.review_models = vec![ChainEntryConfig::route("scout")];
    baseline.agents.worker.categories.insert(
        "wide".into(),
        config::WorkerCategoryBindingConfig {
            review_models: vec![ChainEntryConfig::route("other")],
            ..Default::default()
        },
    );
    let candidate = with_prompts(baseline.clone(), &[("reviewer", "review harder")], &[]);

    // When: the changes are derived.
    let changes = derived(&baseline, &candidate).unwrap();

    // Then: all three models are sent the reviewer's baseline, while no role is swapped.
    let models: Vec<_> = changes.prompts[0]
        .candidate_models
        .iter()
        .map(|model| model.model.as_str())
        .collect();
    assert_eq!(models, ["m", "m2", "m3"]);
    assert!(roles::swapped_roles(&baseline, &candidate).is_empty());
}
