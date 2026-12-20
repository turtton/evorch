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
    fn fail(&mut self, label: &str, error: String) {
        self.checks.push(Check {
            label: label.into(),
            bindings: Vec::new(),
            models: Vec::new(),
            error: Some(error),
            diagnostics: Vec::new(),
        });
    }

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
struct Binding {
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

pub(super) async fn check(
    context: &Context,
    configurations: &[(&str, Option<&toml::Value>)],
    dir: &Path,
) -> Result<Report, EvalError> {
    let mut report = Report {
        skipped_fixed_models: context.deps.models.is_some(),
        checks: Vec::new(),
    };
    let check_isolation = cfg!(windows) && context.deps.isolation == Isolation::Production;
    if (report.skipped_fixed_models && !check_isolation)
        || driver::is_cancelled(context.deps.cancel.as_ref())
    {
        return Ok(report);
    }
    // Live project files may have changed since the captured start. Use the same
    // reconstruction as replay, not the source checkout's current configuration.
    let workspace = match context
        .prepare_workspace(dir.join("preflight-workspace"))
        .await
    {
        Ok(workspace) => workspace,
        Err(error) => {
            report.fail("workspace", error.to_string());
            return Ok(report);
        }
    };
    #[cfg(windows)]
    if check_isolation && let Err(error) = check_windows(context, &workspace).await {
        report.fail("windows_replay", error.evidence()?);
        return Ok(report);
    }
    if report.skipped_fixed_models || driver::is_cancelled(context.deps.cancel.as_ref()) {
        return Ok(report);
    }
    let configs: Vec<_> = configurations
        .iter()
        .map(|(label, overlay)| {
            (
                *label,
                load_config(
                    context.user_config_dir.as_deref(),
                    Some(&workspace.project_dir),
                    *overlay,
                )
                .map_err(|error| error.to_string()),
            )
        })
        .collect();
    let swapped = match configs.as_slice() {
        [(_, Ok(baseline)), (_, Ok(candidate))] => roles::swapped_roles(baseline, candidate),
        _ => Vec::new(),
    };
    // A role-wide model union can hide a missing implicit base route behind a
    // valid category. Resolve the actual starting binding, and independently
    // check each changed child role's base and categories on both sides.
    let mut bindings = BTreeSet::from([Binding {
        role: roles::address(context.thread.role.name())
            .expect("runtime role address")
            .into(),
        category: replay_category(context.thread.role),
    }]);
    for role in &swapped {
        bindings.insert(Binding::base(&role.role));
        for (_, config) in &configs {
            if let Ok(config) = config {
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
    }
    for (label, config) in configs {
        if driver::is_cancelled(context.deps.cancel.as_ref()) {
            return Ok(report);
        }
        report
            .checks
            .push(check_config(context, label, config, &bindings).await);
    }
    if driver::is_cancelled(context.deps.cancel.as_ref()) {
        return Ok(report);
    }
    report.checks.push(
        check_config(
            context,
            "user_simulator",
            Ok(context.simulator.clone()),
            &BTreeSet::from([Binding::base("worker")]),
        )
        .await,
    );
    Ok(report)
}

/// Use the installed, pinned worker and the real frozen repository before
/// contacting a provider. A missing image or an unsupported checkout must
/// never turn a paid comparison into an unmeasurable result.
#[cfg(windows)]
async fn check_windows(context: &Context, workspace: &Workspace) -> Result<(), PhaseError> {
    let start = std::time::Instant::now();
    let measured = context.finish_workspace(workspace).await?;
    if measured.final_tree != workspace.start_tree
        || !measured.diff.is_empty()
        || !measured.pushed_refs.is_empty()
    {
        return Err(PhaseError::Failed(
            "the measurement worker did not reproduce the recorded tree and origin".into(),
        ));
    }
    if let Some(script) = context.verify.clone() {
        let guard = context.guard.clone();
        let project = workspace.project_dir.clone();
        let cancel = context.deps.cancel.clone();
        let budget = context.verify_timeout;
        let ledger = sandbox::SpawnLedger::new();
        let owner = context.own_phase(ledger.clone(), None, None);
        let staged = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let (_keep, signal) = tokio::sync::watch::channel(false);
            let deadline = std::time::Instant::now()
                .checked_add(budget)
                .ok_or("verification timeout is too large")?;
            let plan = Context::isolated_tools(&project, &ledger)?
                .prepare_process(sandbox::exec::ProcessSpec::EvalVerification {
                    script,
                    cwd: project,
                    extra_env: shell_environment(),
                })
                .map_err(because("verification command"))?;
            plan.check_replay_verifier(cancel.as_ref().unwrap_or(&signal), deadline)
                .map_err(because("verification preparation"))
        })
        .await;
        owner.finish().await.map_err(PhaseError::Retirement)?;
        staged.map_err(|error| PhaseError::Retirement(std::io::Error::other(error)))??;
    }
    tracing::debug!(
        elapsed_ms = start.elapsed().as_millis(),
        "checked Windows replay measurement and verification"
    );
    Ok(())
}

async fn check_config(
    context: &Context,
    label: &str,
    config: Result<Config, String>,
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
        let config = config?;
        let model = configured_routed_model(
            &config,
            context.user_config_dir.as_deref(),
            &context.credentials,
            &context.deps.env,
            &bus,
        )?;
        for binding in bindings {
            let entries = binding.entries(&config)?;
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
