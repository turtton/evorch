use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::{Value, json};
use tools::{Permissions, Tool, ToolError, ToolExecutionContext, ToolResult};

use super::groups::{self, Launch, Purpose};
use super::{Shared, parse, thread_cost};
use crate::changes;
use crate::cost::{Cost, PriceTable};
use crate::pins::{self, Overlay, PinnedRun};
use crate::report;
use crate::roles;
use crate::runner::{self, preflight};
use crate::source::{ChatThread, OriginalThread};
use config::{Config, EvalBudgetConfig};

/// The note of a successful start: wait for the group, do not poll for it.
const START_NOTE: &str = "Tell the user the group and the estimated cost, then call wait with no arguments: it returns with the finished group's id when the group ends; read the result once with eval_report {\"group\": ...}. The finished notice text may reach an ancestor instead; if it reaches you, use the group id in it. Check progress only when needed, and do not call eval_report repeatedly to detect completion.";
const ESTIMATE_NOTE: &str = "an estimate: each thread's original cost, repriced at current prices, times its replays (repeat × baseline and candidate); the simulated user's and the judge's requests are not included, and a replay can cost more or less than the original";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartArgs {
    thread_id: String,
    candidate: String,
    #[serde(default)]
    common: Option<String>,
    #[serde(default)]
    regression_thread_ids: Vec<String>,
    #[serde(default)]
    repeat: Option<u32>,
    #[serde(default)]
    regression_repeat: Option<u32>,
}

pub(super) struct Planned {
    pub thread_id: String,
    /// The role the thread started with, which its replays start with.
    pub role: runtime::Role,
    /// The sample as it was when planned.
    pub sample_hash: String,
    pub purpose: Purpose,
    pub problem: String,
    pub repeat: u32,
    pub cost: Cost,
    /// The project root of the workspace rebuilt from the thread's recorded
    /// start, which is where the replays read their project configuration.
    pub(super) project_root: PathBuf,
    /// Keeps `project_root` on disk while the plan is in use.
    pub(super) _probe: Option<std::sync::Arc<pins::Probe>>,
}

impl Planned {
    pub(super) fn replays(&self) -> u32 {
        self.repeat * 2
    }

    pub(super) fn estimate(&self) -> Cost {
        let mut total = Cost::default();
        for _ in 0..self.replays() {
            total.add(&self.cost);
        }
        total
    }
}

pub(super) fn total(plan: &[Planned]) -> Cost {
    let mut total = Cost::default();
    for planned in plan {
        total.add(&planned.estimate());
    }
    total
}

pub(super) fn estimate_value(plan: &[Planned]) -> Value {
    json!({
        "threads": plan.iter().map(|planned| json!({
            "thread_id": planned.thread_id,
            "purpose": planned.purpose,
            "repeat": planned.repeat,
            "replays": planned.replays(),
            "original_cost": report::cost_value(&planned.cost),
            "estimate": report::cost_value(&planned.estimate()),
        })).collect::<Vec<_>>(),
        "total": report::cost_value(&total(plan)),
        "note": ESTIMATE_NOTE,
    })
}

fn usd(cost: &Cost) -> String {
    let mut text = report::usd(cost);
    if !cost.is_complete() {
        text.push_str(&format!(": {}", report::incomplete_reason(cost)));
    }
    text
}

fn models(refs: &[roles::ModelRef]) -> String {
    let models = super::models(refs);
    if models.is_empty() {
        "-".into()
    } else {
        models.join(", ")
    }
}

/// What a comparison's cost presentation is computed from.
pub(super) struct Bounds<'a> {
    pub plan: &'a [Planned],
    /// The models the replays' agents run on, both sides.
    pub models: Vec<roles::ModelRef>,
    /// Whether every price of every model in `models` is known, or why not.
    pub priced: Result<(), String>,
    pub budget: &'a EvalBudgetConfig,
    pub simulator: Vec<roles::ModelRef>,
    pub judge: Vec<roles::ModelRef>,
}

/// Every model any role (child roles, categories and the compactor included)
/// can send to, in the baseline and in the candidate of each sample's own
/// project configuration. The whole set is used rather than the roles the
/// changes reach: a replay delegates, so an unchanged child role is billed too.
pub(super) fn models_under_evaluation(sides: &[(Config, Config)]) -> Vec<roles::ModelRef> {
    let mut found: Vec<roles::ModelRef> = sides
        .iter()
        .flat_map(|(baseline, candidate)| [baseline, candidate])
        .flat_map(|config| {
            roles::ROLES
                .iter()
                .flat_map(|address| roles::role_models(config, address))
        })
        .collect();
    found.sort_by(|a, b| {
        (&a.profile, &a.model, a.attributes).cmp(&(&b.profile, &b.model, b.attributes))
    });
    found.dedup();
    found
}

/// `Ok` when every model in `models` has a known price, so the cost budget
/// applies in full to the agents' requests; otherwise why it may not.
pub(super) fn all_priced(table: &PriceTable, models: &[roles::ModelRef]) -> Result<(), String> {
    if models.is_empty() {
        return Err("no model could be resolved".into());
    }
    models.iter().try_for_each(|model| {
        table
            .ceiling_per_million(model)
            .map(|_| ())
            .ok_or_else(|| format!("{} has an unknown price", model.label()))
    })
}

fn dollars(amount: f64) -> String {
    format!("${amount:.2}")
}

/// How much an evaluation commits to, which the Evaluator tells the user: the number of replays, the models, what
/// the budget allows in money, what is billed outside it, and when the
/// evaluation stops. The cost budget is checked after requests complete, so it
/// is not a hard spending limit, and the text says so.
pub(super) fn bounds_text(bounds: &Bounds) -> String {
    let Bounds {
        plan,
        models: agents,
        priced,
        budget,
        simulator,
        judge,
    } = bounds;
    let replays: u32 = plan.iter().map(Planned::replays).sum();
    let pairs: u32 = plan.iter().map(|planned| planned.repeat).sum();
    let mut text = format!(
        "Runs: {replays} replays ({} threads × baseline and candidate × repeat), each replaying \
         the whole thread with a simulated user, then {pairs} judged pairs.\n",
        plan.len()
    );
    text.push_str(&format!("Models the agents run on: {}\n", models(agents)));
    text.push_str(&format!(
        "Budget per replay, over its whole delegation tree: ${:.2} of agent requests, {} tool calls, {} user turns, {} s.\n",
        budget.max_cost_usd, budget.max_tool_calls, budget.max_user_turns, budget.max_elapsed_secs
    ));
    let per_replay = budget.max_cost_usd;
    text.push_str(&format!(
        "That cost budget allows up to {} per replay, {} for all {replays} replays. It is not a \
         hard spending limit: the budget is checked after requests complete, so a request in \
         flight or parallel sub-runs can pass it.\n",
        dollars(per_replay),
        dollars(per_replay * f64::from(replays)),
    ));
    if let Err(reason) = priced {
        text.push_str(&format!(
            "The cost budget may undercount requests of a model whose prices are not all known \
             ({reason}): it counts only the priced token kinds, and nothing for a model with no \
             price; the other limits still apply to them.\n"
        ));
    }
    text.push_str(&format!(
        "Billed separately, in neither figure above: the simulated user ({}; one request per user \
         turn, up to {} per replay) and the judge ({}; about 3 requests per pair, so about {} in \
         all, more when one is retried).\n",
        models(simulator),
        budget.max_user_turns,
        models(judge),
        pairs * 3,
    ));
    text.push_str(
        "Stops: a replay ends as incomplete when it reaches any budget limit above; once a stop \
         is requested no further replay starts; the evaluations also end if the GUI exits.\n",
    );
    text
}

pub(super) struct StartEvaluation(pub(super) Arc<Shared>);

/// What one planned thread is checked and then pinned on.
struct Checking {
    thread_id: String,
    role: runtime::Role,
    sample_hash: String,
    baseline: Config,
    candidate: Config,
}

/// Everything `eval_start` refuses a start for that its configurations can
/// say, and what each evaluation then runs on: the very values that were
/// checked. Blocking: reads presets and credentials.
fn check_and_pin(
    host: &dyn super::EvaluatorHost,
    user_config_dir: &Path,
    own: &Config,
    common: Option<&Overlay>,
    candidate: &Overlay,
    checking: Vec<Checking>,
) -> Result<(changes::Changes, Vec<PinnedRun>), String> {
    let builtin = runtime::tool_descriptions::BuiltinCatalog::for_evaluation()
        .map_err(|error| error.to_string())?;
    let mut first = None;
    // Per thread, the prompt texts its change summary was made from.
    let mut prompt_diffs = Vec::new();
    for side in &checking {
        let prompt_diff =
            changes::prompt_changes(&side.baseline, &side.candidate, Some(user_config_dir))?;
        let changes = changes::derive(
            &side.baseline,
            &side.candidate,
            &builtin,
            prompt_diff.as_ref(),
        )
        .map_err(|reason| {
            format!(
                "the comparison is not valid for thread {}'s project: {reason}",
                side.thread_id
            )
        })?;
        prompt_diffs.push(prompt_diff);
        first.get_or_insert(changes);
    }
    let access = match host.model_access() {
        Some(access) => access,
        None => super::ModelAccess {
            credentials: sandbox::credential::open_default(user_config_dir.join("credentials"))
                .map_err(|error| format!("the credential store cannot be opened: {error}"))?,
            env: Arc::new(routing::ProcessEnv),
        },
    };
    let samples: Vec<preflight::Sample<'_>> = checking
        .iter()
        .map(|side| preflight::Sample {
            thread_id: &side.thread_id,
            role: side.role,
            baseline: &side.baseline,
            candidate: &side.candidate,
        })
        .collect();
    preflight::start_check(
        &preflight::Composer {
            user_config_dir,
            credentials: &access.credentials,
            env: &access.env,
        },
        own,
        &samples,
    )?;
    drop(samples);
    let pinned = checking
        .into_iter()
        .zip(prompt_diffs)
        .map(|(side, prompt_diff)| {
            let thread_id = side.thread_id;
            let failed = |error| format!("cannot pin the inputs of {thread_id}: {error}");
            let inputs = pins::collect_from(
                Some(user_config_dir),
                Some(side.sample_hash),
                common,
                Some(candidate),
                &side.baseline,
                Some(&side.candidate),
            )
            .map_err(failed)?;
            // A preset edited since the change summary was made would pin texts the
            // record of the change does not describe.
            if let Some(stale) = prompt_diff
                .as_ref()
                .and_then(|diff| diff.stale_side(&inputs))
            {
                return Err(format!(
                    "the prompt texts changed while this evaluation was being checked ({stale} \
                     prompts differ between the change summary and the pinned inputs); call \
                     eval_start again"
                ));
            }
            PinnedRun::new(
                thread_id.clone(),
                inputs,
                own.clone(),
                side.baseline,
                Some(side.candidate),
            )
            .map_err(failed)
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((first.unwrap_or_default(), pinned))
}

impl StartEvaluation {
    async fn plan(&self, args: &StartArgs) -> Result<Vec<Planned>, String> {
        let user = self.0.context.user_config_dir.clone();
        let config = runner::load_config(Some(&user), None, None)
            .map_err(|error| format!("cannot load the configuration: {error}"))?;
        let mut wanted = vec![(
            args.thread_id.clone(),
            Purpose::Target,
            args.repeat.unwrap_or(config.eval.repeat_target),
        )];
        for thread_id in &args.regression_thread_ids {
            if wanted.iter().any(|(known, ..)| known == thread_id) {
                return Err(format!("thread {thread_id} is listed more than once"));
            }
            wanted.push((
                thread_id.clone(),
                Purpose::Regression,
                args.regression_repeat
                    .unwrap_or(config.eval.repeat_regression),
            ));
        }
        if wanted.iter().any(|(.., repeat)| *repeat == 0) {
            return Err("every repeat must be at least 1".into());
        }
        let prices = self.0.prices().await?;
        self.0
            .read(move |database| {
                wanted
                    .into_iter()
                    .map(|(thread_id, purpose, repeat)| {
                        let sample = database
                            .eval_sample(&thread_id)
                            .map_err(super::storage_error)?
                            .ok_or_else(|| {
                                format!("thread {thread_id} is not an evaluation sample; pin it with eval_save_sample first")
                            })?;
                        let thread = OriginalThread::load(database, &thread_id).map_err(|error| {
                            format!("thread {thread_id} cannot be replayed: {error}")
                        })?;
                        let start = database
                            .thread_start_state(&thread_id)
                            .map_err(super::storage_error)?
                            .ok_or_else(|| format!("thread {thread_id} has no recorded start state"))?;
                        let chat = ChatThread::load(database, &thread_id, &start.root_run_id).ok();
                        let cost = thread_cost(database, chat.as_ref(), &start.root_run_id, &prices)?;
                        let probe = std::sync::Arc::new(pins::Probe::prepare(&thread)?);
                        Ok(Planned {
                            thread_id,
                            role: thread.role,
                            sample_hash: sample.content_hash(),
                            purpose,
                            problem: sample.problem,
                            repeat,
                            cost,
                            project_root: probe.project_dir.clone(),
                            _probe: Some(probe),
                        })
                    })
                    .collect()
            })
            .await
    }
}

/// Runs a launch on a blocking thread (each child waits for the process guard's
/// handshake, so it must hold no async worker) with the producer permit moved
/// into it. A caller that drops this future does not cancel the launch: it still
/// starts and registers its evaluations, so the permit must stay held until it
/// returns, or a restart could see the producers drained and then have an
/// evaluation appear.
pub(super) async fn launch_holding<T: Send + 'static>(
    producer: runtime::producer::ProducerPermit,
    launch: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(move || {
        let launched = launch();
        drop(producer);
        launched
    })
    .await
    .unwrap_or_else(|error| Err(error.to_string()))
}

#[async_trait::async_trait]
impl Tool for StartEvaluation {
    fn fixed_host_description(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "eval_start"
    }

    fn description(&self) -> &'static str {
        "Start an evaluation of a candidate overlay on a pinned sample, optionally with other samples as regression checks. It needs no user approval: it starts at once, and its result carries user_cost_summary (the cost estimate, the budget's conversion to money, what is billed outside it and the stop conditions), which you tell the user in the conversation. Each sample replays in the background. After telling the user the group and the cost, call wait with no arguments: it returns when the group ends, with the group id to read once with eval_report, and a notice also arrives. Check eval_report for progress only when you need it; never call it repeatedly to detect completion. Defaults: repeat eval.repeat_target for the sample, eval.repeat_regression for regression samples."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "thread_id": {"type": "string", "minLength": 1, "description": "The pinned sample the evaluation is about."},
                "candidate": {"type": "string", "minLength": 1, "description": "The candidate overlay as TOML, merged over the user's configuration and the common overlay. With a role_profile active, change role_profiles.<name> rather than agents or routing; eval, tools and comment_checker cannot change. A candidate must change something both sides do not share, and cannot change a role's model together with a tool description. An `[eval_candidate]` table can replace prompt bodies of existing roles (`roles.<role>`) and categories (`categories.<category>`) with inline `prompt` text; other `[eval_candidate]` keys are not supported yet."},
                "common": {"type": "string", "minLength": 1, "description": "An overlay both the baseline and the candidate run under, as TOML: only agents, routing, role_profile and role_profiles. Use it to fix the model under evaluation on both sides."},
                "regression_thread_ids": {"type": "array", "items": {"type": "string", "minLength": 1}, "description": "Other pinned samples the candidate must not make worse."},
                "repeat": {"type": "integer", "minimum": 1},
                "regression_repeat": {"type": "integer", "minimum": 1},
            },
            "required": ["thread_id", "candidate"],
            "additionalProperties": false,
        })
    }

    fn permissions(&self) -> Permissions {
        Permissions::process()
    }

    async fn execute(&self, _args: Value) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::error("eval_start needs the calling run"))
    }

    async fn execute_with_context(
        &self,
        ctx: &ToolExecutionContext,
        args: Value,
    ) -> Result<ToolResult, ToolError> {
        if !self.0.lifecycle.producers.is_open() {
            return Ok(ToolResult::error("evaluation host is busy or stopping"));
        }
        // Before anything reads a credential for it.
        if let Err(reason) = self.0.context.host.authorize_run(&ctx.run_id) {
            return Ok(ToolResult::error(reason));
        }
        let args: StartArgs = parse(args)?;
        let user = self.0.context.user_config_dir.clone();
        let unusable = |error| {
            Ok(ToolResult::error(format!(
                "the candidate overlay is unusable: {error}"
            )))
        };
        let (value, section) = match runner::parse_overlay(&args.candidate, Some(&user)) {
            Ok(parsed) => parsed,
            Err(error) => return unusable(error),
        };
        let eval_candidate = match section {
            Some(section) => match crate::candidate::resolve_blocking(section).await {
                Ok(resolved) => Some(resolved),
                Err(error) => return unusable(error),
            },
            None => None,
        };
        let candidate = Overlay {
            text: args.candidate.clone(),
            value,
            eval_candidate,
        };
        let common = match args.common.as_deref().map(|text| {
            runner::parse_common(text, Some(&user)).map(|value| Overlay {
                text: text.to_owned(),
                value,
                eval_candidate: None,
            })
        }) {
            Some(Ok(overlay)) => Some(overlay),
            Some(Err(error)) => {
                return Ok(ToolResult::error(format!(
                    "the common overlay is unusable: {error}"
                )));
            }
            None => None,
        };
        let plan = match self.plan(&args).await {
            Ok(plan) => plan,
            Err(message) => return Ok(ToolResult::error(message)),
        };
        let (baseline_overlay, candidate_overlay) =
            pins::compose(common.as_ref(), Some(&candidate));
        // Each sample's project layer comes from the workspace rebuilt from its
        // recorded start, which is what its replays load, not the live checkout.
        let mut sides = Vec::new();
        for planned in &plan {
            let project = Some(planned.project_root.as_path());
            match (
                runner::load_config(Some(&user), project, baseline_overlay.as_ref()),
                runner::load_candidate_config(
                    Some(&user),
                    project,
                    candidate_overlay.as_ref(),
                    candidate.eval_candidate.as_ref(),
                ),
            ) {
                (Ok(baseline), Ok(candidate)) => sides.push((baseline, candidate)),
                (Err(error), _) | (_, Err(error)) => {
                    return Ok(ToolResult::error(format!(
                        "the overlays are unusable for thread {}'s project: {error}",
                        planned.thread_id
                    )));
                }
            }
        }
        let swapped = roles::swapped_roles(&sides[0].0, &sides[0].1);
        let prices = match self.0.prices().await {
            Ok(prices) => prices,
            Err(message) => return Ok(ToolResult::error(message)),
        };
        let agents = models_under_evaluation(&sides);
        // The simulator, the judge and the budget come from the user's own
        // configuration, as the runner and the report resolve them, never from
        // the common overlay or a project.
        let own = match runner::load_config(Some(&user), None, None) {
            Ok(own) => own,
            Err(error) => {
                return Ok(ToolResult::error(format!(
                    "cannot load the configuration: {error}"
                )));
            }
        };
        let simulator = roles::role_models(&runner::simulator_config(&own).0, "worker");
        let judge = roles::role_models(&report::judge_config(&own).0, "orchestrator");
        let bounds = bounds_text(&Bounds {
            plan: &plan,
            priced: all_priced(&prices, &agents),
            models: agents,
            budget: &own.eval.budget,
            simulator,
            judge,
        });
        let checking: Vec<Checking> = plan
            .iter()
            .zip(sides)
            .map(|(planned, (baseline, candidate))| Checking {
                thread_id: planned.thread_id.clone(),
                role: planned.role,
                sample_hash: planned.sample_hash.clone(),
                baseline,
                candidate,
            })
            .collect();
        let checked = {
            let host = Arc::clone(&self.0.context.host);
            let (user, common, candidate) = (user.clone(), common.clone(), candidate.clone());
            tokio::task::spawn_blocking(move || {
                check_and_pin(
                    host.as_ref(),
                    &user,
                    &own,
                    common.as_ref(),
                    &candidate,
                    checking,
                )
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()))
        };
        let (changes, pinned) = match checked {
            Ok(checked) => checked,
            Err(reason) => {
                return Ok(ToolResult::error(format!(
                    "the evaluation cannot start: {reason}"
                )));
            }
        };
        let estimate = estimate_value(&plan);
        let cost_summary = format!(
            "Estimated total: {}\nThis is {ESTIMATE_NOTE}.\n\nCost and limits:\n{bounds}",
            usd(&total(&plan))
        );
        let launches = plan
            .into_iter()
            .zip(pinned)
            .map(|(planned, pinned)| Launch {
                thread_id: planned.thread_id,
                purpose: planned.purpose,
                repeat: planned.repeat,
                problem: planned.problem,
                pinned: Box::new(pinned),
            })
            .collect();
        let Some(producer) = self.0.lifecycle.producers.try_enter() else {
            return Ok(ToolResult::error("evaluation host is busy or stopping"));
        };
        let shared = Arc::clone(&self.0);
        let (run_id, candidate, common) = (
            ctx.run_id.clone(),
            args.candidate.clone(),
            args.common.clone(),
        );
        let launched = launch_holding(producer, move || {
            groups::launch(&shared, &run_id, &candidate, common.as_deref(), launches)
        })
        .await;
        let record = match launched {
            Ok(record) => record,
            Err(message) => {
                return Ok(ToolResult::error(format!(
                    "the evaluation could not start: {message}"
                )));
            }
        };
        let evaluations: Vec<Value> = record
            .members
            .iter()
            .map(|member| {
                json!({
                    "thread_id": member.thread_id,
                    "purpose": member.purpose,
                    "repeat": member.repeat,
                    "dir": member.dir,
                    "pid": member.pid,
                    "error": member.exit.as_ref().and_then(|exit| exit.error.clone()),
                })
            })
            .collect();
        Ok(crate::safe::success(&json!({
            "started": true,
            "group": record.id,
            "evaluations": evaluations,
            "swapped_roles": swapped.iter().map(|role| json!({
                "role": role.role,
                "baseline": super::models(&role.baseline),
                "candidate": super::models(&role.candidate),
            })).collect::<Vec<_>>(),
            "changes": changes,
            "estimate": estimate,
            "note": START_NOTE,
            // The result is shown to the model as its last 16 KiB and keys serialize in
            // order, so the text to tell the user is the last key: a long list of
            // evaluations or changes cannot push it out of the preview.
            "user_cost_summary": cost_summary,
        })))
    }
}
