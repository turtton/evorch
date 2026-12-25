//! Reject invalid comparisons before starting any replay.

use std::collections::BTreeSet;

use event_bus::{DiagnosticEvent, EventKind};
use serde::{Deserialize, Serialize};

use super::*;

pub(crate) const REPORT_FILE: &str = "preflight.json";

#[derive(Deserialize, Serialize)]
pub(crate) struct Report {
    skipped_fixed_models: bool,
    checks: Vec<Check>,
}

impl Report {
    pub(crate) fn failure(&self) -> Option<String> {
        self.checks.iter().find_map(|check| {
            check
                .error
                .as_ref()
                .map(|error| format!("{}: {error}", check.label))
        })
    }
}

#[derive(Deserialize, Serialize)]
struct Check {
    label: String,
    bindings: Vec<Binding>,
    models: Vec<roles::ModelRef>,
    error: Option<String>,
    diagnostics: Vec<DiagnosticEvent>,
}

#[derive(Clone, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct Binding {
    role: String,
    category: Option<String>,
}

impl Binding {
    fn base(role: &str) -> Self {
        Self {
            role: role.into(),
            category: None,
        }
    }

    fn key(&self) -> String {
        match &self.category {
            Some(category) => format!("{}.categories.{category}", self.role),
            None => self.role.clone(),
        }
    }

    fn entries(&self, config: &Config) -> Result<Vec<config::ChainEntryConfig>, String> {
        if self.role == "roles.compactor" {
            // An unset compactor inherits the running binding already checked.
            return Ok(config.agents.roles.compactor.models.clone());
        }
        config
            .agents
            .binding_for(
                self.role.strip_prefix("roles.").unwrap_or(&self.role),
                self.category.as_deref(),
            )
            .map(|binding| binding.models)
            .map_err(|error| format!("preflight binding `{}`: {error}", self.key()))
    }
}

/// The chains a replay by `thread_role` needs: the starting role's binding, and
/// the base and categories of every role the two sides bind differently.
fn needed_bindings(thread_role: Role, configs: &[&Config]) -> BTreeSet<Binding> {
    let swapped = match configs {
        [baseline, candidate] => roles::swapped_roles(baseline, candidate),
        _ => Vec::new(),
    };
    // A role-wide model union can hide a missing implicit base route behind a
    // valid category. Resolve the actual starting binding, and independently
    // check each changed child role's base and categories on both sides.
    let mut bindings = BTreeSet::from([Binding {
        role: roles::address(thread_role.name())
            .expect("runtime role address")
            .into(),
        category: replay_category(thread_role),
    }]);
    for role in &swapped {
        bindings.insert(Binding::base(&role.role));
        for config in configs {
            let categories: Vec<_> = match role.role.as_str() {
                "worker" => config.agents.worker.categories.keys().collect(),
                "reviewer" => config.agents.reviewer.categories.keys().collect(),
                "roles.advisor" => config.agents.roles.advisor.categories.keys().collect(),
                _ => Vec::new(),
            };
            for category in categories {
                bindings.insert(Binding {
                    role: role.role.clone(),
                    category: Some(category.clone()),
                });
            }
        }
    }
    bindings
}

/// The final-review chains the two sides differ on, as the categories that
/// select them: in the chain itself, the routes it names or their providers.
fn changed_review_chains(baseline: &Config, candidate: &Config) -> Vec<Option<String>> {
    let chain = |config: &Config, category: Option<&str>| {
        let (entries, address) = config.agents.worker.review_chain(category);
        let routes: Vec<_> = entries
            .iter()
            .map(|entry| config.routing.routes.get(&entry.route))
            .collect();
        let providers: Vec<_> = routes
            .iter()
            .flatten()
            .flat_map(|candidates| candidates.iter())
            .map(|candidate| config.providers.get(&candidate.profile))
            .collect();
        serde_json::to_string(&(entries, address, &routes, providers)).unwrap_or_default()
    };
    let categories: BTreeSet<&String> = baseline
        .agents
        .worker
        .categories
        .keys()
        .chain(candidate.agents.worker.categories.keys())
        .collect();
    std::iter::once(None)
        .chain(categories.into_iter().map(Some))
        .filter(|category| {
            let category = category.map(String::as_str);
            chain(baseline, category) != chain(candidate, category)
        })
        .map(Option::<&String>::cloned)
        .collect()
}

/// One thread `eval_start` plans, with the two sides it would be replayed under.
pub(crate) struct Sample<'a> {
    pub thread_id: &'a str,
    pub role: Role,
    pub baseline: &'a Config,
    pub candidate: &'a Config,
}

/// What the start check composes models from, as the replays do.
pub(crate) struct Composer<'a> {
    pub user_config_dir: &'a Path,
    pub credentials: &'a Arc<dyn CredentialStore>,
    pub env: &'a Arc<dyn EnvLookup>,
}

impl Composer<'_> {
    fn compose(
        &self,
        who: &str,
        config: &Config,
    ) -> Result<Arc<runtime::compose::RoutedModel>, String> {
        // Its diagnostics are not the user's: the reason is returned instead.
        let bus = Arc::new(EventBus::new(64));
        configured_routed_model(
            config,
            Some(self.user_config_dir),
            self.credentials,
            self.env,
            &bus,
        )
        .map_err(|error| format!("{who}: its configuration cannot be built: {error}"))
    }
}

/// Every chain an evaluation of `samples` needs resolves and has a member a run
/// could use now: both sides' bindings, the final-review chains the candidate
/// changes, and the simulator and judge of the user's configuration. Nothing is
/// sent to a provider. Each replay's own preflight ([`check`]) checks further, so
/// a start that passes here can still be refused there, before any replay: it
/// needs every route listed in its provider's fetched model catalog and every
/// Claude Agent SDK profile set up.
///
/// # Errors
/// Which configuration cannot be used, and why.
pub(crate) fn start_check(
    composer: &Composer<'_>,
    user: &Config,
    samples: &[Sample<'_>],
) -> Result<(), String> {
    let own = composer.compose("the user's configuration", user)?;
    for sample in samples {
        let mut sides = Vec::new();
        for (label, config) in [(BASELINE, sample.baseline), (CANDIDATE, sample.candidate)] {
            let who = format!("thread {} ({label})", sample.thread_id);
            let model = composer.compose(&who, config)?;
            sides.push((who, config, model));
        }
        let bindings = needed_bindings(sample.role, &[sample.baseline, sample.candidate]);
        for (who, config, model) in &sides {
            for binding in &bindings {
                usable_binding(who, model, config, binding)?;
            }
        }
        for category in changed_review_chains(sample.baseline, sample.candidate) {
            for (who, config, model) in &sides {
                let (entries, address) = config.agents.worker.review_chain(category.as_deref());
                if !entries.is_empty() {
                    usable_chain(who, model, config, &address, entries)?;
                }
            }
        }
    }
    usable_binding(
        "the user simulator",
        &own,
        &simulator_config(user).0,
        &Binding::base("worker"),
    )?;
    usable_binding(
        "the judge",
        &own,
        &crate::report::judge_config(user).0,
        &Binding::base("orchestrator"),
    )
}

fn usable_binding(
    who: &str,
    model: &runtime::compose::RoutedModel,
    config: &Config,
    binding: &Binding,
) -> Result<(), String> {
    let entries = binding
        .entries(config)
        .map_err(|error| format!("{who}: {error}"))?;
    if binding.role == "roles.compactor" && entries.is_empty() {
        return Ok(());
    }
    usable_chain(who, model, config, &binding.key(), &entries)
}

/// The chain resolves and at least one member can serve a new run: its client is
/// ready, and its protocol carries the route's attributes.
fn usable_chain(
    who: &str,
    model: &runtime::compose::RoutedModel,
    config: &Config,
    key: &str,
    entries: &[config::ChainEntryConfig],
) -> Result<(), String> {
    let routes = model
        .preflight_chain(key, entries)
        .map_err(|error| format!("{who}: {error}"))?;
    let mut problems = BTreeSet::new();
    for route in &routes {
        let problem = model.new_run_local_problem(&route.profile).or_else(|| {
            config
                .providers
                .get(&route.profile)
                .and_then(|provider| provider.api_protocol.attribute_problem(route.attributes))
        });
        let Some(problem) = problem else {
            return Ok(());
        };
        problems.insert(format!("{}/{}: {problem}", route.profile, route.model_id));
    }
    let problems = if problems.is_empty() {
        "it has no model route".to_owned()
    } else {
        problems.into_iter().collect::<Vec<_>>().join("; ")
    };
    Err(format!(
        "{who}: no member of `{key}` can be used: {problems}"
    ))
}

pub(super) async fn check(
    context: &Context,
    configurations: &[(&str, &Config)],
    dir: &Path,
) -> Report {
    let mut report = Report {
        skipped_fixed_models: context.deps.models.is_some(),
        checks: Vec::new(),
    };
    if report.skipped_fixed_models {
        return report;
    }
    // The clone a replay starts from must be buildable before any replay starts.
    if let Err(error) = workspace::prepare(
        &context.thread.source_toplevel,
        &context.thread.snapshot,
        &dir.join("preflight-workspace"),
        &context.identity,
    ) {
        report.checks.push(Check {
            label: "workspace".into(),
            bindings: Vec::new(),
            models: Vec::new(),
            error: Some(error.to_string()),
            diagnostics: Vec::new(),
        });
        return report;
    }
    let configs: Vec<_> = configurations.iter().map(|(_, config)| *config).collect();
    let bindings = needed_bindings(context.thread.role, &configs);
    for &(label, config) in configurations {
        report
            .checks
            .push(check_config(context, label, config, &bindings).await);
    }
    report.checks.push(
        check_config(
            context,
            "user_simulator",
            &context.simulator,
            &BTreeSet::from([Binding::base("worker")]),
        )
        .await,
    );
    report
}

async fn check_config(
    context: &Context,
    label: &str,
    config: &Config,
    bindings: &BTreeSet<Binding>,
) -> Check {
    let bus = Arc::new(EventBus::new(BUS_CAPACITY));
    let mut receiver = bus.subscribe();
    let mut check = Check {
        label: label.into(),
        bindings: bindings.iter().cloned().collect(),
        models: Vec::new(),
        error: None,
        diagnostics: Vec::new(),
    };
    let result = async {
        let model = configured_routed_model(
            config,
            context.user_config_dir.as_deref(),
            &context.credentials,
            &context.deps.env,
            &bus,
        )?;
        for binding in bindings {
            let entries = binding.entries(config)?;
            if binding.role == "roles.compactor" && entries.is_empty() {
                continue;
            }
            let routes = model
                .preflight_chain(&binding.key(), &entries)
                .map_err(|error| error.to_string())?;
            check.models.extend(routes.into_iter().map(|route| {
                roles::ModelRef {
                    provider_type: config
                        .providers
                        .get(&route.profile)
                        .map(|profile| profile.provider_type),
                    profile: route.profile,
                    model: route.model_id,
                    attributes: route.attributes,
                }
            }));
        }
        check.models.sort_by(|a, b| {
            (&a.profile, &a.model, a.attributes).cmp(&(&b.profile, &b.model, b.attributes))
        });
        check.models.dedup();
        if check.models.is_empty() {
            return Err("no model routes are configured for the preflight roles".into());
        }
        // A profile whose Claude Agent SDK backend is not set up lists its models like any
        // other, then refuses every request: only its own readiness says so before a replay.
        for profile in check
            .models
            .iter()
            .map(|model| model.profile.as_str())
            .collect::<BTreeSet<_>>()
        {
            if let Some(reason) = AgentModel::new_run_setup_problem(model.as_ref(), profile) {
                return Err(reason);
            }
        }
        let routes: Vec<_> = check
            .models
            .iter()
            .map(|model| routing::ResolvedRoute {
                profile: model.profile.clone(),
                model_id: model.model.clone(),
                attributes: model.attributes,
            })
            .collect();
        model
            .preflight_routes(&routes)
            .await
            .map_err(|error| error.to_string())
    }
    .await;
    check.error = result.err();
    // All producers above are awaited. A bus sentinel, not a timeout, closes the
    // evidence stream even when no diagnostics were produced.
    bus.emit(event_bus::Event::new(
        event_bus::MessageEvent::MessageDelta {
            delta: "preflight complete".into(),
            run_id: None,
        },
    ));
    while let Ok(event) = receiver.recv().await {
        match event.kind {
            EventKind::Diagnostic(event) => check.diagnostics.push(event),
            EventKind::Message(event_bus::MessageEvent::MessageDelta {
                delta,
                run_id: None,
            }) if delta == "preflight complete" => break,
            _ => {}
        }
    }
    check
}
