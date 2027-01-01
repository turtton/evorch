//! delegate メタ操作のハンドラ。

use config::agent_categories::CategoryId;
use serde::Deserialize;

use super::{DispatchResult, error, parse, parse_category, parse_role, success};
use crate::agent_loop::LoopState;
use crate::compose::FrozenImageTargets;
use crate::{AgentRuntime, InterruptKind, RunConfig};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DelegateArgs {
    target: DelegateTarget,
    prompt: String,
    #[serde(default)]
    background: bool,
    #[serde(default)]
    interactive: bool,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    load_skills: Vec<String>,
    #[serde(default)]
    output_attachments: serde_json::Value,
    #[serde(default, deserialize_with = "present_review_of")]
    review_of: Option<crate::RunId>,
    /// A leaf of the caller's plan for the child to follow; see `bind_delegate_plan`.
    #[serde(default)]
    plan_task_id: Option<String>,
}

fn present_review_of<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<crate::RunId>, D::Error> {
    crate::RunId::deserialize(de).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DelegateTarget {
    role: String,
    #[serde(default, deserialize_with = "present_category")]
    category: Option<String>,
}

fn present_category<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// The refusal of a delegation to an image target that no configured model can serve.
fn target_unavailable(role: agents::Role, category: Option<&str>) -> String {
    serde_json::json!({
        "code":"target_unavailable", "role":crate::compose::role_key(role), "category":category,
        "reason":"image_input",
        "message":crate::compose::image_target_unavailable(role, category)
    })
    .to_string()
}

impl DelegateTarget {
    /// `hidden` names what the run is not offered: it is refused, and named in no suggestion.
    fn resolve(
        self,
        hidden: &FrozenImageTargets,
    ) -> Result<(agents::Role, Option<String>), String> {
        // Reject Orchestrator under any spelling before the registry lookup, so the
        // caller learns why, rather than that the role is unknown.
        if parse_role(&self.role).is_ok_and(|role| role == agents::Role::Orchestrator) {
            return Err(serde_json::json!({
                "code":"role_not_delegable", "role":self.role,
                "message":"target.role=orchestrator cannot be delegated; Orchestrator is root-only. Delegate single-role work to another role."
            })
            .to_string());
        }
        let Some(target) = config::agent_roles::delegate_spelling(&self.role) else {
            return Err(serde_json::json!({
                "code":"unknown_role", "role":self.role,
                "message":format!("unknown target.role: {}", self.role)
            })
            .to_string());
        };
        let role = parse_role(&self.role)?;
        if hidden.multimodal_looker && role == agents::Role::MultimodalLooker {
            return Err(target_unavailable(role, self.category.as_deref()));
        }
        let Some(category) = self.category else {
            return Ok((role, None));
        };
        let offered = |id: CategoryId| !(hidden.worker_visual && id == CategoryId::Visual);
        if role == agents::Role::Worker && parse_category(&category).is_ok_and(|id| !offered(id)) {
            return Err(target_unavailable(role, Some(&category)));
        }
        let categories: Vec<_> = target
            .public_categories()
            .map(|category| category.id)
            .filter(|id| offered(*id))
            .collect();
        if categories.is_empty() {
            let owner = parse_category(&category)
                .ok()
                .filter(|id| offered(*id))
                .map_or_else(String::new, |category| {
                    format!(
                        " Category `{category}` belongs to target.role={}.",
                        category.role()
                    )
                });
            return Err(format!(
                "target.role={} has no public categories; omit target.category. Use target={}.{owner}",
                self.role,
                serde_json::json!({"role": self.role}),
            ));
        }
        let valid = categories
            .iter()
            .map(|category| category.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        // A retired, internal or misspelled name is not an alias for anything: name the choices.
        let category = parse_category(&category).map_err(|message| {
            format!(
                "{message}. Valid target.category for target.role={}: {valid}; omit target.category to use the {} base binding.",
                self.role, self.role
            )
        })?;
        if !offered(category) {
            return Err(format!(
                "target.category `{category}` is not offered. Valid target.category for target.role={}: {valid}; omit target.category to use the {} base binding.",
                self.role, self.role
            ));
        }
        if !categories.contains(&category) {
            let owner = category.role();
            return Err(format!(
                "target.category `{category}` is only valid for target.role={owner}. Use target={{\"role\":\"{owner}\",\"category\":\"{category}\"}}, or omit target.category to use the {} base binding. Valid target.category for target.role={}: {valid}.",
                self.role, self.role
            ));
        }
        Ok((role, Some(category.to_string())))
    }
}

/// Rejects top-level role/category, echoing the caller's own values as a target.
fn misplaced_target_error(input: &serde_json::Value, hidden: &FrozenImageTargets) -> String {
    let message = "invalid arguments: put role and category inside the required target object.";
    let role = input.get("role").and_then(serde_json::Value::as_str);
    let category = input
        .get("category")
        .and_then(serde_json::Value::as_str)
        .and_then(|category| parse_category(category).ok())
        .filter(|category| !(hidden.worker_visual && *category == CategoryId::Visual));
    let offered = |role: &str| {
        config::agent_roles::delegate_spelling(role)
            .is_some_and(|target| !(hidden.multimodal_looker && target.role == "multimodal_looker"))
    };
    let target = match (role, category) {
        (_, Some(category)) => {
            serde_json::json!({"role": category.role(), "category": category.as_str()})
        }
        (Some(role), None) if offered(role) => {
            serde_json::json!({"role": role})
        }
        _ => return message.to_owned(),
    };
    format!("{message} Use target={target}.")
}

/// load_skills を検証し、重複を除去した注入名リストを返す (issue #53 / AC6)。
///
/// 空ならそのまま空を返す (レジストリ参照も行わない)。空でない場合は、
/// 子 run の生成・モデル呼び出しより前に fail-closed で検証する: レジストリ
/// 未接続なら "not configured"、未知の名前なら "unknown skill" (未信頼プロジェクトで
/// 除外した名前ならその理由と対処) を運ぶエラー。
/// 重複は最初の出現位置を保持して除去する。
fn validate_load_skills(state: &LoopState, names: &[String]) -> Result<Vec<String>, String> {
    let mut unique: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        if !unique.contains(name) {
            unique.push(name.clone());
        }
    }
    if unique.is_empty() {
        return Ok(unique);
    }
    let Some(registry) = state.skills() else {
        return Err("skill registry is not configured".to_string());
    };
    for name in &unique {
        if registry.get(name).is_none() {
            return Err(registry.unknown_skill_message(name));
        }
        if let Some(reason) = state.revoked_skill(name) {
            return Err(reason);
        }
    }
    Ok(unique)
}

pub(super) async fn delegate(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> DispatchResult {
    let child = match spawn_delegate(state, runtime, input) {
        Ok(child) => child,
        Err(result) => return result,
    };
    if let Some(id) = state.meta_call_id.clone() {
        state
            .delegate_wait_calls
            .push(crate::quiesce::DelegateWaitCall {
                tool_call_id: id,
                child,
            });
    }
    // A child may ask for a decision before it can finish. Use the same
    // attention-aware wait exposed to the model, so the parent can answer it.
    let result = super::runs::waiting::wait_for_delegates(
        state,
        runtime,
        serde_json::json!({"run_id": child.to_string()}),
    )
    .await;
    // The leaf holds the child's state before the parent reads the result.
    runtime.project_delegate_link(child);
    if should_cleanup_wait(state, &result) {
        cleanup_delegates(runtime, std::iter::once(child)).await;
    }
    if result.ends_run_loop() {
        return result;
    }
    let mut result = project_direct_wait_result(result, child);
    if !state.clean_retired {
        result.observations.foreground = state.take_foreground_completion(child);
        state.delegate_wait_calls.retain(|call| call.child != child);
    }
    result
}

fn project_direct_wait_result(result: DispatchResult, child: crate::RunId) -> DispatchResult {
    let project = |content: &str| {
        let snapshot = serde_json::from_str::<serde_json::Value>(content).ok()?;
        let run = delegate_snapshot(&snapshot, child)?;
        Some(delegate_result_value(&snapshot, run, true))
    };
    if result.result.is_error {
        return result;
    }
    let Some(value) = project(&result.result.content) else {
        return error(format!("missing child wait result for {child}"));
    };
    let mut dispatch = super::serialize(&value);
    if let Some(live) = result.live_content.as_deref().and_then(project) {
        dispatch.set_legacy_preview(live.to_string());
    }
    dispatch.result.progress = result.result.progress;
    dispatch.observations = result.observations;
    dispatch
        .observations
        .completions
        .retain(|receipt| receipt.child == child);
    let child_id = child.to_string();
    dispatch
        .observations
        .child_progress
        .retain(|progress| progress.run_id == child_id);
    dispatch
}

// The error is a whole tool result, produced once on a refused spawn; boxing it would
// only add an allocation to a path that is already the exception.
#[allow(clippy::result_large_err)]
pub(crate) fn spawn_delegate(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    input: serde_json::Value,
) -> Result<crate::RunId, DispatchResult> {
    let _external = runtime
        .external_admission_guard()
        .map_err(|e| error(e.to_string()))?;
    let hidden = state.image_targets.hidden();
    if input.get("role").is_some() || input.get("category").is_some() {
        return Err(error(misplaced_target_error(&input, &hidden)));
    }
    let attachments_present = input.get("output_attachments").is_some();
    let args = match parse::<DelegateArgs>(input) {
        Ok(args) => args,
        Err(message) => return Err(error(message)),
    };
    let target = format!(
        "role={} category={}",
        args.target.role,
        args.target.category.as_deref().unwrap_or("-")
    );
    let (role, category) = match args.target.resolve(&hidden) {
        Ok(target) => target,
        Err(message) => return Err(error(message)),
    };
    let review_basis = if let Some(worker) = args.review_of {
        if role != agents::Role::Reviewer || category.is_some() {
            return Err(error(
                "review_of is only allowed for target={\"role\":\"reviewer\"} without a category",
            ));
        }
        Some(
            runtime
                .final_review_basis(state.caller_run_id(), worker, state.run_config())
                .map_err(error)?,
        )
    } else {
        None
    };
    let load_skills = match validate_load_skills(state, &args.load_skills) {
        Ok(load_skills) => load_skills,
        Err(message) => return Err(error(message)),
    };
    let attachments = if attachments_present {
        serde_json::from_value::<Vec<crate::output_attachments::OutputAttachment>>(args.output_attachments)
            .map_err(|_| error(crate::output_attachments::invalid("output_attachments must be an array of {run_id, output_ref} objects, with no extra fields or nulls.")))?
    } else {
        Vec::new()
    };
    let sources = crate::output_attachments::validate(attachments).map_err(error)?;
    let prompt =
        crate::output_attachments::expand(runtime, state.caller_run_id(), args.prompt, &sources)
            .map_err(error)?;
    let mut config = RunConfig {
        interactive: args.interactive,
        name: args.name.clone(),
        category,
        review_basis,
        planner_scratch: role == agents::Role::Planner && runtime.planner_scratch_available(),
        allowed_skill_roots: state.allowed_skill_roots(&load_skills),
        load_skills,
        ..RunConfig::default()
    };
    if !sources.is_empty() {
        let final_prompt = AgentRuntime::prepare_child_initial_prompt(prompt.clone(), &config);
        crate::output_attachments::validate_final_prompt(
            state.caller_run_id(),
            role,
            config.name.as_deref(),
            &final_prompt,
        )
        .map_err(error)?;
        config.prepared_initial_prompt = Some(final_prompt);
    }
    // An offered image target is judged once more, before the child exists, against the model
    // that would serve it: the one of the project it inherits, which may have changed since
    // this run started.
    let role_key = crate::compose::role_key(role);
    if config::delegation_targets::requirement(role_key, config.category.as_deref()).is_some() {
        let mut probe = config.clone();
        runtime
            .shared
            .bind_project(Some(state.caller_run_id()), &mut probe);
        if runtime
            .shared
            .model_for(&probe)
            .image_target_refusal(role, config.category.as_deref())
            .is_some()
        {
            return Err(error(target_unavailable(role, config.category.as_deref())));
        }
    }
    let plan_request = crate::conversation_plan::link::DelegatePlanRequest {
        task_id: args.plan_task_id.clone(),
    };
    let mut refused = None;
    let mut bound = None;
    let bind_plan = |child: crate::RunId| {
        bound = Some(child);
        runtime
            .bind_delegate_plan(state, child, &plan_request)
            .map_err(|reason| {
                refused = Some(reason.clone());
                crate::RuntimeError::Model { reason }
            })
    };
    if args.background {
        let started = runtime.delegate_background_as_child_with(
            state.caller_run_id(),
            role,
            prompt,
            config,
            bind_plan,
        );
        return Err(match started {
            Ok(run_id) => {
                runtime.follow_delegate(run_id);
                state.plan_reminder.start_issued(run_id.to_string());
                state.record_background_delegate(run_id.to_string(), target);
                success(run_id.to_string())
            }
            Err(runtime_error) => match refused {
                Some(reason) => error(reason),
                None => {
                    if let Some(child) = bound {
                        runtime.settle_failed_delegate(child);
                    }
                    error(runtime_error.to_string())
                }
            },
        });
    }
    let (child, completion) = match runtime.delegate_awaited_child_with(
        state.caller_run_id(),
        (role, prompt, config),
        bind_plan,
    ) {
        Ok(started) => started,
        Err(runtime_error) => {
            return Err(match refused {
                Some(reason) => error(reason),
                None => {
                    if let Some(child) = bound {
                        runtime.settle_failed_delegate(child);
                    }
                    error(runtime_error.to_string())
                }
            });
        }
    };
    runtime.follow_delegate(child);
    state.plan_reminder.start_issued(child.to_string());
    state.foreground_completions.push((child, completion));
    state.emit_delegated(&state.caller_run_id().to_string(), &child.to_string());
    Ok(child)
}

pub(crate) async fn wait_delegates(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    children: Vec<Result<crate::RunId, DispatchResult>>,
) -> Vec<DispatchResult> {
    let spawned: Vec<_> = children
        .iter()
        .map(|child| child.as_ref().ok().copied())
        .collect();
    let mut results = collect_delegate_results(state, runtime, children).await;
    for child in spawned.iter().flatten() {
        runtime.project_delegate_link(*child);
    }
    if !state.clean_retired && !results.iter().any(DispatchResult::ends_run_loop) {
        for (child, result) in spawned.into_iter().zip(&mut results) {
            if let Some(child) = child {
                result.observations.foreground = state.take_foreground_completion(child);
            }
        }
    }
    results
}

async fn collect_delegate_results(
    state: &mut LoopState,
    runtime: &AgentRuntime,
    children: Vec<Result<crate::RunId, DispatchResult>>,
) -> Vec<DispatchResult> {
    let run_ids = children
        .iter()
        .filter_map(|child| child.as_ref().ok())
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    if run_ids.is_empty() {
        return children.into_iter().filter_map(Result::err).collect();
    }
    // One wait covers the whole wave and returns when any child needs a
    // decision, while preserving each delegate call's own tool result.
    let mut waited = super::runs::waiting::wait_for_delegates(
        state,
        runtime,
        serde_json::json!({"run_ids":run_ids, "mode":"all"}),
    )
    .await;
    if should_cleanup_wait(state, &waited) {
        cleanup_delegates(
            runtime,
            children
                .iter()
                .filter_map(|child| child.as_ref().ok().copied()),
        )
        .await;
    }
    if waited.ends_run_loop() {
        return children
            .into_iter()
            .map(|_| super::exit_run_loop())
            .collect();
    }
    if waited.result.is_error {
        let message = waited.result.content;
        return children
            .into_iter()
            .map(|child| child.err().unwrap_or_else(|| error(message.clone())))
            .collect();
    }
    let snapshot: serde_json::Value = match serde_json::from_str(&waited.result.content) {
        Ok(snapshot) => snapshot,
        Err(parse_error) => {
            return children
                .into_iter()
                .map(|child| {
                    child.err().unwrap_or_else(|| {
                        error(format!("invalid child wait result: {parse_error}"))
                    })
                })
                .collect();
        }
    };
    let live_snapshot: Option<serde_json::Value> = waited
        .live_content
        .as_deref()
        .map(|content| serde_json::from_str(content).expect("serialized legacy wait snapshot"));
    let interrupted = snapshot["events"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|e| e["kind"] != "run_completed" && e["kind"] != "turn_completed")
    }) || snapshot["inbox_ready"] == true
        || snapshot["user_input_ready"] == true;
    let mut first = true;
    children
        .into_iter()
        .map(|child| match child {
            Err(result) => result,
            Ok(run_id) => {
                let run = delegate_snapshot(&snapshot, run_id);
                let mut dispatch = project_delegate_snapshot(&snapshot, run, run_id, interrupted);
                if let Some(live) = &live_snapshot {
                    let projected = project_delegate_snapshot(
                        live,
                        delegate_snapshot(live, run_id),
                        run_id,
                        interrupted,
                    );
                    dispatch.set_legacy_preview(projected.result.content);
                }
                if !dispatch.result.is_error {
                    dispatch.observations.child_progress = waited
                        .observations
                        .child_progress
                        .iter()
                        .filter(|progress| progress.run_id == run_id.to_string())
                        .cloned()
                        .collect();
                }
                if run.is_some_and(is_completed_snapshot) {
                    dispatch.observations.completions = waited
                        .observations
                        .completions
                        .iter()
                        .filter(|n| n.child == run_id)
                        .cloned()
                        .collect();
                }
                if first && interrupted && !dispatch.result.is_error {
                    dispatch.observations.questions =
                        std::mem::take(&mut waited.observations.questions);
                    dispatch.observations.events = std::mem::take(&mut waited.observations.events);
                    dispatch.observations.shell = std::mem::take(&mut waited.observations.shell);
                    first = false;
                }
                dispatch
            }
        })
        .collect()
}

fn delegate_snapshot(
    snapshot: &serde_json::Value,
    run_id: crate::RunId,
) -> Option<&serde_json::Value> {
    let id = run_id.to_string();
    snapshot["runs"]
        .as_array()?
        .iter()
        .find(|run| run["run_id"] == id)
}

fn project_delegate_snapshot(
    snapshot: &serde_json::Value,
    run: Option<&serde_json::Value>,
    run_id: crate::RunId,
    interrupted: bool,
) -> DispatchResult {
    match run {
        Some(run) => super::serialize(&delegate_result_value(snapshot, run, interrupted)),
        None => error(format!("missing child wait result for {run_id}")),
    }
}

fn is_completed_snapshot(run: &serde_json::Value) -> bool {
    super::runs::waiting::terminal(run) || run["status"] == "turn_completed"
}

fn delegate_result_value(
    snapshot: &serde_json::Value,
    run: &serde_json::Value,
    interrupted: bool,
) -> serde_json::Value {
    let completed = is_completed_snapshot(run);
    let mut value = if completed {
        run.clone()
    } else {
        serde_json::json!({
            "run_id": run["run_id"],
            "phase": run["phase"],
            "needs_user_input": run["needs_user_input"],
            "has_pending_question": run["has_pending_question"],
        })
    };
    if interrupted || !completed {
        // Keep the payload for every global observation that the delegate can ACK.
        for field in [
            "inbox_ready",
            "messages",
            "user_input_ready",
            "answer_ready",
            "question_ids",
            "attention_question_ids",
            "events",
            "shell_jobs",
        ] {
            if let Some(field_value) = snapshot.get(field) {
                value[field] = field_value.clone();
            }
        }
    }
    value
}

fn should_cleanup_wait(state: &LoopState, result: &DispatchResult) -> bool {
    let interrupted = state.interrupted();
    !state.clean_retired
        && interrupted != Some(InterruptKind::Stop)
        // A replay revocation alone never cancels children. An explicit Cancel
        // must still drain them, even if it interrupted a parked safe point.
        && (result.result.is_error
            || (result.ends_run_loop() && interrupted == Some(InterruptKind::Cancel)))
}

pub(crate) async fn cleanup_delegates(
    runtime: &AgentRuntime,
    children: impl IntoIterator<Item = crate::RunId>,
) {
    let waits: Vec<_> = children
        .into_iter()
        .map(|child| {
            if let Err(error) = runtime.cancel(child) {
                tracing::warn!(%child, %error, "delegate cleanup cancellation failed");
            }
            async move {
                if let Err(error) = runtime.wait(child).await {
                    tracing::warn!(%child, %error, "delegate cleanup wait failed");
                }
            }
        })
        .collect();
    futures_util::future::join_all(waits).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A target the run is not offered is refused under every spelling, and no message about
    /// another input error names it.
    #[test]
    fn a_hidden_image_target_is_refused_and_never_suggested() {
        let both = FrozenImageTargets {
            multimodal_looker: true,
            worker_visual: true,
        };
        let refusal = |role: &str, category: Option<&str>| {
            let mut input = serde_json::json!({"role": role});
            if let Some(category) = category {
                input["category"] = category.into();
            }
            let target: DelegateTarget = serde_json::from_value(input).unwrap();
            target.resolve(&both).unwrap_err()
        };
        for (role, category, key) in [
            ("multimodal_looker", None, "multimodal_looker"),
            ("multimodallooker", None, "multimodal_looker"),
            ("worker", Some("visual"), "worker"),
        ] {
            let error: serde_json::Value = serde_json::from_str(&refusal(role, category)).unwrap();
            assert_eq!(error["code"], "target_unavailable");
            assert_eq!(error["reason"], "image_input");
            assert_eq!(error["role"], key);
            assert_eq!(error["category"], serde_json::json!(category));
        }
        for (role, category) in [
            ("explorer", "visual"),
            ("reviewer", "visual"),
            ("worker", "unknown"),
            ("reviewer", "unknown"),
        ] {
            let error = refusal(role, Some(category));
            let named = error
                .replace(&format!("`{category}`"), "")
                .replace(&format!("unknown category: {category}"), "");
            assert!(!named.contains("visual"), "{error}");
        }
        let misplaced = misplaced_target_error(
            &serde_json::json!({"role": "multimodal_looker", "category": "visual"}),
            &both,
        );
        assert!(!misplaced.contains("Use target="), "{misplaced}");
    }

    /// The dispatch decision for every accepted and refused spelling, byte for byte.
    #[test]
    fn delegate_resolution_matrix_is_locked() {
        const ACCEPTED: [&str; 10] = [
            "explorer",
            "worker",
            "reviewer",
            "web_researcher",
            "planner",
            "advisor",
            "oracle",
            "multimodal_looker",
            "multimodallooker",
            "evaluator",
        ];
        const REFUSED: [&str; 12] = [
            "Worker",
            "PLANNER",
            "webresearcher",
            "WebResearcher",
            "Oracle",
            "MultimodalLooker",
            "orchestrator",
            "Orchestrator",
            "compactor",
            "image_generator",
            "unknown",
            "",
        ];
        let resolve = |role: &str, category: Option<&str>| {
            let mut input = serde_json::json!({"role": role});
            if let Some(category) = category {
                input["category"] = category.into();
            }
            let target: DelegateTarget = serde_json::from_value(input.clone()).unwrap();
            match target.resolve(&Default::default()) {
                Ok((role, category)) => {
                    serde_json::json!({"input": input, "ok": [role, category]})
                }
                Err(error) => serde_json::json!({"input": input, "error": error}),
            }
        };
        let categories: Vec<_> = std::iter::once(None)
            .chain(
                config::agent_categories::CategoryId::ALL
                    .iter()
                    .map(|id| Some(id.as_str())),
            )
            .chain(["plan", "deep", "unknown"].map(Some))
            .collect();
        let mut rows = Vec::new();
        for role in ACCEPTED {
            rows.extend(categories.iter().map(|category| resolve(role, *category)));
        }
        for role in REFUSED {
            rows.extend([None, Some("quick")].map(|category| resolve(role, category)));
        }
        for role in ACCEPTED.into_iter().chain(REFUSED) {
            let input = serde_json::json!({"role": role});
            let error = misplaced_target_error(&input, &Default::default());
            rows.push(serde_json::json!({"misplaced": input, "error": error}));
        }
        let rows: Vec<_> = rows.iter().map(ToString::to_string).collect();
        crate::golden::assert_golden(
            "delegate_resolve_matrix.json",
            &format!("[\n{}\n]\n", rows.join(",\n")),
        );
    }

    #[tokio::test]
    async fn accepted_clean_stop_refuses_delegate_before_begin_without_registering_a_child() {
        use crate::{AgentInvocationContext, AgentModel, Role, RuntimeError};
        use providers::{ChatResponse, ContentBlock, FinishReason, Message, ToolSpec};
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Default)]
        struct DelegateModel {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
            calls: AtomicUsize,
            child_calls: AtomicUsize,
            messages: Mutex<Vec<Message>>,
        }
        #[async_trait::async_trait]
        impl AgentModel for DelegateModel {
            fn requires_admission(&self) -> bool {
                false
            }
            fn selected_model(&self, _: Role, _: Option<&str>) -> String {
                "delegate-fence".into()
            }
            async fn complete(
                &self,
                _: &AgentInvocationContext,
                role: Role,
                messages: &[Message],
                _: &[ToolSpec],
            ) -> Result<ChatResponse, RuntimeError> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst);
                if role != Role::Orchestrator {
                    self.child_calls.fetch_add(1, Ordering::SeqCst);
                }
                let content = if call == 0 {
                    self.entered.notify_one();
                    self.release.notified().await;
                    vec![ContentBlock::ToolUse {
                        id: "after-stop".into(),
                        name: "delegate".into(),
                        input: serde_json::json!({
                            "target": {"role": "worker"}, "prompt": "must not start"
                        }),
                    }]
                } else {
                    *self.messages.lock().unwrap() = messages.to_vec();
                    vec![ContentBlock::Text {
                        text: "done".into(),
                    }]
                };
                Ok(ChatResponse {
                    message: Message {
                        role: providers::Role::Assistant,
                        content,
                    },
                    usage: Default::default(),
                    usage_reported: true,
                    finish_reason: if call == 0 {
                        FinishReason::ToolUse
                    } else {
                        FinishReason::Stop
                    },
                })
            }
        }
        let model = Arc::new(DelegateModel::default());
        let bus = Arc::new(event_bus::EventBus::new(64));
        let runtime = AgentRuntime::new(
            bus.clone(),
            Arc::new(tools::ToolExecutor::new(bus)),
            model.clone(),
        );
        let parent = runtime.delegate_background(
            Role::Orchestrator,
            "delegate after the fence".into(),
            RunConfig::default(),
        );
        model.entered.notified().await;
        // This is the accepted owner's admission-only phase. Deliberately do
        // not begin_clean_stop: the later manual-gate acquisition has not won.
        runtime.close_clean_stop_admission();
        assert!(!runtime.clean_stop_requested());
        model.release.notify_one();
        assert_eq!(
            runtime.wait(parent).await.unwrap(),
            event_bus::AgentRunPhase::Done
        );
        assert!(matches!(
            runtime.external_admission_guard(),
            Err(RuntimeError::RestartBusy)
        ));
        assert!(matches!(
            runtime.delegate_chat(
                "after-stop",
                Role::Worker,
                "must not start".into(),
                RunConfig::default()
            ),
            Err(RuntimeError::RestartBusy)
        ));
        assert_eq!(runtime.list_agents().len(), 1);
        assert_eq!(model.child_calls.load(Ordering::SeqCst), 0);
        assert_eq!(model.calls.load(Ordering::SeqCst), 2);
        let messages = model.messages.lock().unwrap();
        let results = messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    ..
                } if tool_call_id == "after-stop" => Some((content, is_error)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert!(*results[0].1);
        assert!(matches!(results[0].0.as_slice(),
            [providers::ToolResultContent::Text { text }] if text == &RuntimeError::RestartBusy.to_string()));
    }

    #[test]
    fn direct_idle_projection_keeps_global_payload_with_its_receipts() {
        let parent = crate::RunId::new(1);
        let child = crate::RunId::new(2);
        let snapshot = serde_json::json!({
            "runs": [
                {"run_id":parent.to_string(), "status":"completed", "phase":"Done"},
                {"run_id":child.to_string(), "status":"turn_completed", "output":"child body", "turn_generation":7}
            ],
            "inbox_ready":true, "user_input_ready":true, "answer_ready":true,
            "messages":[{"message_id":"message", "sender_run_id":"parent", "recipient_run_id":"caller",
                         "kind":"send", "content":"ordinary message", "reply_to":null}],
            "question_ids":["answer"], "attention_question_ids":["question"],
            "events":[{"kind":"shell", "job_id":"job"}, {"kind":"lane", "notification_id":"notice"}],
            "shell_jobs":[{"job_id":"job", "call_id":"original-shell", "content":"shell body"}]
        });
        let mut waited = super::super::serialize(&snapshot);
        let mut legacy = snapshot.clone();
        legacy["runs"][1]["output"] = serde_json::json!("owner's child preview");
        legacy["shell_jobs"][0]["content"] = serde_json::json!("owner's shell preview");
        waited.set_legacy_preview(legacy.to_string());
        waited.result.progress = Some(tools::Progress::Advanced);
        waited
            .observations
            .messages
            .push(crate::mailbox::QueuedMessage::explicit(
                serde_json::from_value(snapshot["messages"][0].clone()).unwrap(),
            ));
        waited.observations.questions.push("question".into());
        waited.observations.events.push("lane:notice".into());
        waited
            .observations
            .child_progress
            .push(crate::meta::observations::ChildProgress::new(
                &child.to_string(),
                Some(7),
            ));
        let projected = project_direct_wait_result(waited, child);
        let value: serde_json::Value = serde_json::from_str(&projected.result.content).unwrap();
        let live: serde_json::Value = serde_json::from_str(
            projected
                .live_content
                .as_deref()
                .expect("owner's projected preview"),
        )
        .unwrap();
        let mut expected_live = value.clone();
        expected_live["output"] = legacy["runs"][1]["output"].clone();
        expected_live["shell_jobs"] = legacy["shell_jobs"].clone();
        assert_eq!(live, expected_live);
        assert!(projected.result.has_agent_redactions());
        assert_eq!(value["output"], "child body");
        assert_eq!(value["turn_generation"], 7);
        for field in [
            "inbox_ready",
            "messages",
            "user_input_ready",
            "answer_ready",
            "question_ids",
            "attention_question_ids",
            "events",
            "shell_jobs",
        ] {
            assert_eq!(
                value[field], snapshot[field],
                "lost global payload: {field}"
            );
        }
        assert_eq!(projected.result.progress, Some(tools::Progress::Advanced));
        assert_eq!(projected.observations.messages.len(), 1);
        assert_eq!(
            projected.observations.messages[0].message.message_id,
            "message"
        );
        assert_eq!(projected.observations.questions, ["question"]);
        assert_eq!(projected.observations.events, ["lane:notice"]);
        assert_eq!(
            projected.observations.child_progress[0].run_id,
            child.to_string()
        );
    }
}
