//! マージ済み設定の許可フィールドを厳格に検査します。
//!
//! ADR 0014 の HARD contract として、未知キーによる typo の黙殺と平文 credential の
//! 混入を、型へのデシリアライズより前に完全な config path 付きで拒否します。

use crate::ConfigError;
use crate::agent_categories::{CategoryId, categories_for_role, category_for_role};
use crate::types::{EditToolConfig, ReasoningReplay};

const RESTART_TARGET_KEYS: &[&str] = &[
    "path",
    "argv",
    "result_suffix",
    "gui_suffix",
    "core_suffix",
    "resolve_timeout_secs",
];
const RESTART_KEYS: &[&str] = &["timeout_secs", "update_hold_secs", "targets"];

const ROOT_KEYS: &[&str] = &[
    "version",
    "core",
    "web",
    "providers",
    "model_presets",
    "model_tool_descriptions",
    "routing",
    "role_profile",
    "role_profiles",
    "panel",
    "diagnostics",
    "permissions",
    "metrics",
    "self_improvement",
    "agents",
    "rules",
    "compaction",
    "budget",
    "orchestration",
    "sandbox",
    "comment_checker",
    "tools",
    "eval",
    "storage",
    "pull_requests",
    "issue_submission",
    "discord",
    "federation",
    "cloud",
];
const CLOUD_KEYS: &[&str] = &[
    "provider",
    "region",
    "monthly_budget_usd",
    "budget_warn_percent",
    "max_environments",
    "at_cap",
];
pub(crate) const PROJECT_CLOUD_KEYS: &[&str] = &[
    "enabled",
    "provider",
    "region",
    "monthly_budget_usd",
    "budget_warn_percent",
    "max_environments",
    "at_cap",
];
const CLOUD_CREDENTIAL_MESSAGE: &str = "a cloud provider token must not be stored in config (ADR 0056); store it in the credential store with `evorch cloud token set`";
const PROVIDER_KEYS: &[&str] = &[
    "provider_type",
    "type",
    "api_protocol",
    "base_url",
    "credential",
    "api_key_env",
    "models",
    "excluded_models",
    "default_model",
    "edit_tool",
    "show_quota",
    "backend",
    "sdk_live",
    "sdk_fallback",
    "max_concurrent_requests",
    "stop_at_quota_used_percent",
    "stop_below_balance_usd",
    "management_credential",
    "supports_fast",
];
const KEYRING_KEYS: &[&str] = &["type", "service", "account"];
const MODEL_ENTRY_KEYS: &[&str] = &[
    "id",
    "enabled",
    "kind",
    "metadata_source",
    "metadata_ref",
    "preset",
    "context_window",
    "input_price",
    "output_price",
    "cache_read_price",
    "cache_write_price",
    "fast_price",
    "price_tiers",
    "effort_levels",
    "edit_tool",
    "reasoning_replay",
    "image_input",
];
const FAST_PRICE_KEYS: &[&str] = &["input", "output", "cache_read", "cache_write"];
const PRICE_TIER_KEYS: &[&str] = &[
    "above_input_tokens",
    "input",
    "output",
    "cache_read",
    "cache_write",
];
const MODEL_PRESET_KEYS: &[&str] = &[
    "context_window",
    "max_output_tokens",
    "input_price_per_million_usd",
    "output_price_per_million_usd",
];
const ENV_KEYS: &[&str] = &["type", "var"];
const ROUTING_KEYS: &[&str] = &["routes", "cooldown", "fallback"];
const COOLDOWN_KEYS: &[&str] = &["quota_secs", "rate_limit_secs"];
const FALLBACK_KEYS: &[&str] = &["max_retry_after_wait_secs"];
const ROLE_PROFILE_KEYS: &[&str] = &["agents", "routing"];
const ROUTE_CANDIDATE_KEYS: &[&str] = &["profile", "model", "auto", "speed", "daybreak"];
const CHAIN_ENTRY_KEYS: &[&str] = &["route", "reasoning_effort", "preset", "when_unavailable"];
const PANEL_KEYS: &[&str] = &["layout", "keybinds"];
const DIAGNOSTICS_KEYS: &[&str] = &[
    "log_level",
    "log_dir",
    "persistence",
    "retain_terminal_task_progress",
];
const PERMISSIONS_KEYS: &[&str] = &["preset"];
const METRICS_KEYS: &[&str] = &["enabled", "retention_days"];
const ISSUE_SUBMISSION_KEYS: &[&str] = &["mode", "repository"];
const FEDERATION_KEYS: &[&str] = &["accept_peers", "clusters"];
const DISCORD_KEYS: &[&str] = &["bindings"];
const DISCORD_BINDING_KEYS: &[&str] = &[
    "enabled",
    "project_root",
    "intake_thread",
    "lead_thread",
    "bot_user_id",
    "credential",
    "users",
    "guilds",
];
const DISCORD_GUILD_KEYS: &[&str] = &["quarantine_role_id", "roles", "channels"];
const DISCORD_CHANNEL_KEYS: &[&str] = &[
    "content_disclosure_confirmed",
    "auto_reply",
    "discover_public_threads",
    "thread_auto_reply",
];
const DISCORD_CREDENTIAL_KEYS: &[&str] = &["type", "service", "account"];
const DISCORD_RULE_KEYS: &[&str] = &["visibility", "standing", "note"];

const PULL_REQUESTS_KEYS: &[&str] = &[
    "enabled",
    "auto_fix_enabled",
    "include_in_review",
    "pending_poll_seconds",
    "stable_poll_seconds",
    "review_max_age_seconds",
    "review_refresh_timeout_seconds",
    "fetch_timeout_seconds",
    "backoff_max_seconds",
];
const STORAGE_KEYS: &[&str] = &["thread_index", "thread_retention"];
const THREAD_RETENTION_KEYS: &[&str] = &[
    "auto_archive_after_days",
    "closed_lane_archive_after_days",
    "archived_delete_after_days",
    "tool_body_delete_after_days",
    "archived_temp_file_delete_after_days",
];
const THREAD_INDEX_KEYS: &[&str] = &["enabled", "max_bytes"];
const SELF_IMPROVEMENT_KEYS: &[&str] = &[
    "enabled",
    "draft_dir",
    "max_candidates",
    "evidence_max_bytes",
    "daily_limit",
    "duplicate_cooldown_secs",
    "collect_diagnostics",
    "collect_lessons",
    "auto_on_boundaries",
];
const AGENTS_KEYS: &[&str] = &["orchestrator", "explorer", "worker", "reviewer", "roles"];
const ADDITIONAL_ROLE_KEYS: &[&str] = &[
    "web_researcher",
    "planner",
    "advisor",
    "multimodal_looker",
    "evaluator",
    "compactor",
    "image_generator",
];
const RULES_KEYS: &[&str] = &[
    "context_window_tokens",
    "response_headroom_tokens",
    "max_injection_bytes",
];
const COMPACTION_KEYS: &[&str] = &[
    "enabled",
    "threshold",
    "context_window_tokens",
    "model_overrides",
    "keep_recent_tokens",
    "cooldown_turns",
    "failure_cooldown_turns",
    "summary_idle_timeout_secs",
    "summary_timeout_secs",
    "max_compactions_per_run",
    "max_summary_bytes",
    "summarizer",
    "idle",
];
const ORCHESTRATION_KEYS: &[&str] = &["max_review_rounds"];
const BUDGET_KEYS: &[&str] = &[
    "max_tool_calls",
    "max_tokens",
    "max_elapsed_secs",
    "max_no_progress_rounds",
    "max_file_rereads",
    "max_identical_tool_call_repeats",
];
const SANDBOX_KEYS: &[&str] = &[
    "cpu_limit",
    "web_tools_enabled",
    "escalation_approval",
    "escalate_to_user_on_deny",
    "auto_review_prompt",
    "merge_required_checks",
    "macos",
];
const SANDBOX_MACOS_KEYS: &[&str] = &["homebrew"];
const COMMENT_CHECKER_KEYS: &[&str] = &["enabled", "binary", "timeout_ms", "prompt"];
const TOOLS_KEYS: &[&str] = &["browser", "run_js"];
const BROWSER_TOOLS_KEYS: &[&str] = &[
    "enabled",
    "executable",
    "max_pages",
    "max_tabs",
    "coordinate_actions",
];
const RUN_JS_KEYS: &[&str] = &[
    "enabled",
    "default_timeout_ms",
    "max_timeout_ms",
    "memory_limit_mib",
    "max_tool_calls",
    "scopes",
];
const EVAL_KEYS: &[&str] = &[
    "user_simulator",
    "judge",
    "budget",
    "repeat_target",
    "repeat_regression",
];
const EVAL_BUDGET_KEYS: &[&str] = &[
    "max_user_turns",
    "max_cost_usd",
    "max_tool_calls",
    "max_elapsed_secs",
];
const EVAL_BINDINGS: &[&str] = &["user_simulator", "judge"];
const WORKER_BINDING_KEYS: &[&str] = &[
    "models",
    "review_models",
    "preset",
    "family_presets",
    "generation",
    "categories",
];
const WORKER_CATEGORY_KEYS: &[&str] = &[
    "models",
    "review_models",
    "preset",
    "family_presets",
    "generation",
];
const ROLE_BINDING_KEYS: &[&str] = &[
    "models",
    "preset",
    "family_presets",
    "generation",
    "categories",
];
const CATEGORY_BINDING_KEYS: &[&str] = &["models", "preset", "family_presets", "generation"];
const GENERATION_KEYS: &[&str] = &["temperature", "max_tokens"];
const CREDENTIAL_LIKE_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api_token",
    "access_token",
    "auth_token",
    "refresh_token",
    "token",
    "secret",
    "client_secret",
    "secret_key",
    "api_secret",
    "password",
    "passphrase",
    "credential_value",
    "credentials",
    "private_key",
    "bearer_token",
];
pub(crate) const CREDENTIAL_MESSAGE: &str = "plaintext credential value must not be stored in config (ADR 0014); use the credential reference instead: credential = { type = \"keyring\", service = \"evorch\", account = \"...\" } or credential = { type = \"env\", var = \"...\" }";

/// 廃止済みのセクションが残っていれば、削除が必要なことを示して拒否する。
///
/// `[ownership]` は ADR 0024 で導入された旧プロセス間所有権の設定で、
/// ADR 0045 の単一 core 化で機構ごと廃止された。黙って無視も自動書き換えもしない。
fn reject_removed_sections(root: &toml::value::Table) -> Result<(), ConfigError> {
    if root.contains_key("ownership") {
        return Err(ConfigError::InvalidField {
            path: "ownership".to_owned(),
            message: "the [ownership] section was removed with the ADR 0024 inter-process thread \
                      ownership mechanism (removed by ADR 0045); delete the whole [ownership] section from the config file"
                .to_owned(),
        });
    }
    Ok(())
}

/// マージ済み設定に未知キーまたは平文 credential がないことを検査する。
///
/// # Errors
/// 最初に見つかった違反を [`ConfigError::InvalidField`] として返す。
pub(crate) fn validate_strict(merged: &toml::Value) -> Result<(), ConfigError> {
    let Some(root) = merged.as_table() else {
        return Ok(());
    };
    reject_removed_sections(root)?;
    check_keys(root, "", ROOT_KEYS)?;

    if let Some(presets) = root.get("model_presets").and_then(toml::Value::as_table) {
        for (name, value) in presets {
            if let Some(preset) = value.as_table() {
                check_keys(preset, &format!("model_presets.{name}"), MODEL_PRESET_KEYS)?;
            }
        }
    }

    if let Some(providers) = root.get("providers").and_then(toml::Value::as_table) {
        for (name, value) in providers {
            let Some(profile) = value.as_table() else {
                continue;
            };
            let profile_path = format!("providers.{name}");
            validate_provider(profile, &profile_path)?;
        }
    }

    if let Some(routing) = root.get("routing").and_then(toml::Value::as_table) {
        validate_routing(routing, "routing")?;
    }
    if let Some(agents) = root.get("agents").and_then(toml::Value::as_table) {
        validate_agents(agents, "agents")?;
    }
    validate_role_profiles(root)?;
    validate_section(root, "panel", PANEL_KEYS)?;
    validate_section(root, "diagnostics", DIAGNOSTICS_KEYS)?;
    validate_section(root, "permissions", PERMISSIONS_KEYS)?;
    validate_section(root, "metrics", METRICS_KEYS)?;
    validate_section(root, "self_improvement", SELF_IMPROVEMENT_KEYS)?;
    validate_section(root, "rules", RULES_KEYS)?;
    validate_section(root, "compaction", COMPACTION_KEYS)?;
    validate_section(root, "budget", BUDGET_KEYS)?;
    validate_section(root, "sandbox", SANDBOX_KEYS)?;
    validate_section(root, "comment_checker", COMMENT_CHECKER_KEYS)?;
    validate_section(root, "tools", TOOLS_KEYS)?;
    validate_section(root, "pull_requests", PULL_REQUESTS_KEYS)?;
    validate_section(root, "issue_submission", ISSUE_SUBMISSION_KEYS)?;
    validate_section(root, "federation", FEDERATION_KEYS)?;
    if let Some(cloud) = root.get("cloud").and_then(toml::Value::as_table) {
        validate_cloud_keys(cloud, CLOUD_KEYS)?;
    }
    validate_discord(root)?;
    validate_section(root, "core", &["idle_grace_secs", "restart"])?;
    if let Some(restart) = root
        .get("core")
        .and_then(|v| v.get("restart"))
        .and_then(toml::Value::as_table)
    {
        check_keys(restart, "core.restart", RESTART_KEYS)?;
        if let Some(targets) = restart.get("targets").and_then(toml::Value::as_table) {
            for (id, target) in targets {
                if let Some(target) = target.as_table() {
                    check_keys(
                        target,
                        &format!("core.restart.targets.{id}"),
                        RESTART_TARGET_KEYS,
                    )?;
                }
            }
        }
    }
    validate_section(
        root,
        "web",
        &["enabled", "port", "allowed_hosts", "allowed_origins"],
    )?;
    if let Some(tools) = root.get("tools").and_then(toml::Value::as_table)
        && let Some(browser) = tools.get("browser").and_then(toml::Value::as_table)
    {
        check_keys(browser, "tools.browser", BROWSER_TOOLS_KEYS)?;
    }
    if let Some(sandbox) = root.get("sandbox").and_then(toml::Value::as_table)
        && let Some(macos) = sandbox.get("macos").and_then(toml::Value::as_table)
    {
        check_keys(macos, "sandbox.macos", SANDBOX_MACOS_KEYS)?;
    }
    if let Some(tools) = root.get("tools").and_then(toml::Value::as_table)
        && let Some(run_js) = tools.get("run_js").and_then(toml::Value::as_table)
    {
        check_keys(run_js, "tools.run_js", RUN_JS_KEYS)?;
        validate_run_js_scopes(run_js)?;
    }
    validate_eval(root)?;
    validate_section(root, "storage", STORAGE_KEYS)?;
    if let Some(storage) = root.get("storage").and_then(toml::Value::as_table)
        && let Some(thread_index) = storage.get("thread_index").and_then(toml::Value::as_table)
    {
        check_keys(thread_index, "storage.thread_index", THREAD_INDEX_KEYS)?;
    }
    if let Some(storage) = root.get("storage").and_then(toml::Value::as_table)
        && let Some(retention) = storage
            .get("thread_retention")
            .and_then(toml::Value::as_table)
    {
        check_keys(retention, "storage.thread_retention", THREAD_RETENTION_KEYS)?;
    }
    validate_section(root, "orchestration", ORCHESTRATION_KEYS)
}

/// The keys of a user or project `[cloud]` table. A credential-like key is refused with the
/// command that stores the token.
pub(crate) fn validate_cloud_keys(
    table: &toml::value::Table,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    reject_cloud_credentials(table)?;
    check_keys(table, "cloud", allowed)
}

fn reject_cloud_credentials(table: &toml::value::Table) -> Result<(), ConfigError> {
    if let Some(key) = table.keys().find(|key| is_credential_like(key)) {
        return Err(ConfigError::InvalidField {
            path: field_path("cloud", key),
            message: CLOUD_CREDENTIAL_MESSAGE.to_string(),
        });
    }
    Ok(())
}

fn validate_run_js_scopes(run_js: &toml::value::Table) -> Result<(), ConfigError> {
    let Some(scopes) = run_js.get("scopes") else {
        return Ok(());
    };
    let Some(scopes) = scopes.as_array() else {
        return Err(ConfigError::InvalidField {
            path: "tools.run_js.scopes".into(),
            message: "must be an array of strings".into(),
        });
    };
    for (index, scope) in scopes.iter().enumerate() {
        let path = format!("tools.run_js.scopes[{index}]");
        let Some(scope) = scope.as_str() else {
            return Err(ConfigError::InvalidField {
                path,
                message: "must be a string".into(),
            });
        };
        crate::validate_run_js_scope(scope)
            .map_err(|message| ConfigError::InvalidField { path, message })?;
    }
    Ok(())
}

/// Lenient loading drops scopes that name a role or category this build does
/// not know (as it drops unknown categories); other malformed values stay for
/// the strict check to refuse.
fn retain_known_run_js_scopes(run_js: &mut toml::value::Table, ignored: &mut Vec<String>) {
    let Some(scopes) = run_js.get_mut("scopes").and_then(toml::Value::as_array_mut) else {
        return;
    };
    let mut index = 0;
    scopes.retain(|scope| {
        let keep = scope
            .as_str()
            .is_none_or(|scope| crate::validate_run_js_scope(scope).is_ok() || scope.is_empty());
        if !keep {
            ignored.push(format!("tools.run_js.scopes[{index}]"));
        }
        index += 1;
        keep
    });
}

fn validate_eval(root: &toml::value::Table) -> Result<(), ConfigError> {
    validate_section(root, "eval", EVAL_KEYS)?;
    let Some(eval) = root.get("eval").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    if let Some(budget) = eval.get("budget").and_then(toml::Value::as_table) {
        check_keys(budget, "eval.budget", EVAL_BUDGET_KEYS)?;
    }
    for name in EVAL_BINDINGS {
        let Some(binding) = eval.get(*name).and_then(toml::Value::as_table) else {
            continue;
        };
        let path = format!("eval.{name}");
        check_keys(binding, &path, CATEGORY_BINDING_KEYS)?;
        validate_chain_entries(binding, &path, "models")?;
        if let Some(generation) = binding.get("generation").and_then(toml::Value::as_table) {
            check_keys(generation, &format!("{path}.generation"), GENERATION_KEYS)?;
        }
    }
    Ok(())
}

/// 読み込み時に未対応のキーだけを取り除く。値はログに出さず、パスのみ返す。
/// 平文 credential に見えるキーは従来どおり拒否する。
pub(crate) fn remove_unknown_fields(merged: &mut toml::Value) -> Result<Vec<String>, ConfigError> {
    let mut ignored = Vec::new();
    let Some(root) = merged.as_table_mut() else {
        return Ok(ignored);
    };
    // A removed section is refused even where unknown keys are otherwise dropped:
    // ignoring it would hide that the setting no longer does anything.
    reject_removed_sections(root)?;
    retain_known(root, "", ROOT_KEYS, &mut ignored);

    if let Some(presets) = root
        .get_mut("model_presets")
        .and_then(toml::Value::as_table_mut)
    {
        for (name, value) in presets {
            if let Some(preset) = value.as_table_mut() {
                retain_known(
                    preset,
                    &format!("model_presets.{name}"),
                    MODEL_PRESET_KEYS,
                    &mut ignored,
                );
            }
        }
    }

    if let Some(providers) = root
        .get_mut("providers")
        .and_then(toml::Value::as_table_mut)
    {
        for (name, value) in providers {
            let Some(profile) = value.as_table_mut() else {
                continue;
            };
            let path = format!("providers.{name}");
            reject_plaintext_keys(profile, &path, PROVIDER_KEYS)?;
            retain_known(profile, &path, PROVIDER_KEYS, &mut ignored);
            if let Some(credential) = profile
                .get_mut("credential")
                .and_then(toml::Value::as_table_mut)
            {
                let allowed = match credential.get("type").and_then(toml::Value::as_str) {
                    Some("keyring") => Some(KEYRING_KEYS),
                    Some("env") => Some(ENV_KEYS),
                    _ => None,
                };
                if let Some(allowed) = allowed {
                    let credential_path = format!("{path}.credential");
                    reject_plaintext_keys(credential, &credential_path, allowed)?;
                    retain_known(credential, &credential_path, allowed, &mut ignored);
                }
            }
            if let Some(models) = profile
                .get_mut("models")
                .and_then(toml::Value::as_array_mut)
            {
                for (index, model) in models.iter_mut().enumerate() {
                    if let Some(table) = model.as_table_mut() {
                        let model_path = format!("{path}.models[{index}]");
                        retain_known(table, &model_path, MODEL_ENTRY_KEYS, &mut ignored);
                        retain_price_tables(table, &model_path, &mut ignored);
                    }
                }
            }
        }
    }

    if let Some(routing) = root.get_mut("routing").and_then(toml::Value::as_table_mut) {
        strip_routing(routing, "routing", &mut ignored);
    }
    if let Some(agents) = root.get_mut("agents").and_then(toml::Value::as_table_mut) {
        strip_agents(agents, "agents", &mut ignored);
    }
    if let Some(profiles) = root
        .get_mut("role_profiles")
        .and_then(toml::Value::as_table_mut)
    {
        for (name, value) in profiles {
            let Some(profile) = value.as_table_mut() else {
                continue;
            };
            let path = format!("role_profiles.{name}");
            retain_known(profile, &path, ROLE_PROFILE_KEYS, &mut ignored);
            if let Some(routing) = profile
                .get_mut("routing")
                .and_then(toml::Value::as_table_mut)
            {
                strip_routing(routing, &format!("{path}.routing"), &mut ignored);
            }
            if let Some(agents) = profile
                .get_mut("agents")
                .and_then(toml::Value::as_table_mut)
            {
                strip_agents(agents, &format!("{path}.agents"), &mut ignored);
            }
        }
    }

    let sections: &[(&str, &[&str])] = &[
        ("panel", PANEL_KEYS),
        ("diagnostics", DIAGNOSTICS_KEYS),
        ("permissions", PERMISSIONS_KEYS),
        ("metrics", METRICS_KEYS),
        ("self_improvement", SELF_IMPROVEMENT_KEYS),
        ("rules", RULES_KEYS),
        ("compaction", COMPACTION_KEYS),
        ("budget", BUDGET_KEYS),
        ("sandbox", SANDBOX_KEYS),
        ("comment_checker", COMMENT_CHECKER_KEYS),
        ("orchestration", ORCHESTRATION_KEYS),
        ("tools", TOOLS_KEYS),
        ("eval", EVAL_KEYS),
        ("storage", STORAGE_KEYS),
        ("pull_requests", PULL_REQUESTS_KEYS),
        ("issue_submission", ISSUE_SUBMISSION_KEYS),
        ("federation", FEDERATION_KEYS),
        ("core", &["idle_grace_secs", "restart"]),
        (
            "web",
            &["enabled", "port", "allowed_hosts", "allowed_origins"],
        ),
    ];
    for &(name, allowed) in sections {
        if let Some(table) = root.get_mut(name).and_then(toml::Value::as_table_mut) {
            retain_known(table, name, allowed, &mut ignored);
        }
    }
    strip_discord(root, &mut ignored)?;
    if let Some(cloud) = root.get_mut("cloud").and_then(toml::Value::as_table_mut) {
        reject_cloud_credentials(cloud)?;
        retain_known(cloud, "cloud", CLOUD_KEYS, &mut ignored);
    }
    if let Some(restart) = root
        .get_mut("core")
        .and_then(|v| v.get_mut("restart"))
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(restart, "core.restart", RESTART_KEYS, &mut ignored);
        if let Some(targets) = restart
            .get_mut("targets")
            .and_then(toml::Value::as_table_mut)
        {
            for (id, target) in targets {
                if let Some(target) = target.as_table_mut() {
                    retain_known(
                        target,
                        &format!("core.restart.targets.{id}"),
                        RESTART_TARGET_KEYS,
                        &mut ignored,
                    );
                }
            }
        }
    }
    if let Some(browser) = root
        .get_mut("tools")
        .and_then(toml::Value::as_table_mut)
        .and_then(|tools| tools.get_mut("browser"))
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(browser, "tools.browser", BROWSER_TOOLS_KEYS, &mut ignored);
    }
    if let Some(macos) = root
        .get_mut("sandbox")
        .and_then(toml::Value::as_table_mut)
        .and_then(|sandbox| sandbox.get_mut("macos"))
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(macos, "sandbox.macos", SANDBOX_MACOS_KEYS, &mut ignored);
    }
    if let Some(run_js) = root
        .get_mut("tools")
        .and_then(toml::Value::as_table_mut)
        .and_then(|tools| tools.get_mut("run_js"))
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(run_js, "tools.run_js", RUN_JS_KEYS, &mut ignored);
        retain_known_run_js_scopes(run_js, &mut ignored);
    }
    if let Some(thread_index) = root
        .get_mut("storage")
        .and_then(toml::Value::as_table_mut)
        .and_then(|storage| storage.get_mut("thread_index"))
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(
            thread_index,
            "storage.thread_index",
            THREAD_INDEX_KEYS,
            &mut ignored,
        );
    }
    if let Some(retention) = root
        .get_mut("storage")
        .and_then(toml::Value::as_table_mut)
        .and_then(|storage| storage.get_mut("thread_retention"))
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(
            retention,
            "storage.thread_retention",
            THREAD_RETENTION_KEYS,
            &mut ignored,
        );
    }
    if let Some(eval) = root.get_mut("eval").and_then(toml::Value::as_table_mut) {
        strip_eval(eval, &mut ignored);
    }
    Ok(ignored)
}

fn strip_eval(eval: &mut toml::value::Table, ignored: &mut Vec<String>) {
    if let Some(budget) = eval.get_mut("budget").and_then(toml::Value::as_table_mut) {
        retain_known(budget, "eval.budget", EVAL_BUDGET_KEYS, ignored);
    }
    for name in EVAL_BINDINGS {
        let Some(binding) = eval.get_mut(*name).and_then(toml::Value::as_table_mut) else {
            continue;
        };
        let path = format!("eval.{name}");
        retain_known(binding, &path, CATEGORY_BINDING_KEYS, ignored);
        strip_chain_entries(binding, &path, "models", ignored);
        if let Some(generation) = binding
            .get_mut("generation")
            .and_then(toml::Value::as_table_mut)
        {
            retain_known(
                generation,
                &format!("{path}.generation"),
                GENERATION_KEYS,
                ignored,
            );
        }
    }
}

fn strip_routing(routing: &mut toml::value::Table, path: &str, ignored: &mut Vec<String>) {
    retain_known(routing, path, ROUTING_KEYS, ignored);
    if let Some(cooldown) = routing
        .get_mut("cooldown")
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(
            cooldown,
            &format!("{path}.cooldown"),
            COOLDOWN_KEYS,
            ignored,
        );
    }
    if let Some(fallback) = routing
        .get_mut("fallback")
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(
            fallback,
            &format!("{path}.fallback"),
            FALLBACK_KEYS,
            ignored,
        );
    }
    let Some(routes) = routing
        .get_mut("routes")
        .and_then(toml::Value::as_table_mut)
    else {
        return;
    };
    for (name, candidates) in routes {
        if let Some(candidates) = candidates.as_array_mut() {
            for (index, candidate) in candidates.iter_mut().enumerate() {
                if let Some(table) = candidate.as_table_mut() {
                    retain_known(
                        table,
                        &format!("{path}.routes.{name}[{index}]"),
                        ROUTE_CANDIDATE_KEYS,
                        ignored,
                    );
                }
            }
        }
    }
}

fn strip_agents(agents: &mut toml::value::Table, path: &str, ignored: &mut Vec<String>) {
    retain_known(agents, path, AGENTS_KEYS, ignored);
    for (role, value) in agents {
        if role == "roles" {
            if let Some(roles) = value.as_table_mut() {
                let roles_path = format!("{path}.roles");
                retain_known(roles, &roles_path, ADDITIONAL_ROLE_KEYS, ignored);
                for (name, binding) in roles {
                    strip_role_binding(binding, &format!("{roles_path}.{name}"), name, ignored);
                }
            }
        } else {
            strip_role_binding(value, &format!("{path}.{role}"), role, ignored);
        }
    }
}

fn strip_role_binding(value: &mut toml::Value, path: &str, role: &str, ignored: &mut Vec<String>) {
    let Some(binding) = value.as_table_mut() else {
        return;
    };
    let worker = role == "worker";
    retain_known(
        binding,
        path,
        if worker {
            WORKER_BINDING_KEYS
        } else {
            ROLE_BINDING_KEYS
        },
        ignored,
    );
    strip_chain_entries(binding, path, "models", ignored);
    if worker {
        strip_chain_entries(binding, path, "review_models", ignored);
    }
    if let Some(generation) = binding
        .get_mut("generation")
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(
            generation,
            &format!("{path}.generation"),
            GENERATION_KEYS,
            ignored,
        );
    }
    if matches!(role, "orchestrator" | "worker" | "reviewer" | "advisor")
        && let Some(categories) = binding
            .get_mut("categories")
            .and_then(toml::Value::as_table_mut)
    {
        let categories_path = format!("{path}.categories");
        let category_names: Vec<_> = categories_for_role(role)
            .map(|category| category.id.as_str())
            .collect();
        retain_known(categories, &categories_path, &category_names, ignored);
        for (name, value) in categories {
            let Some(category) = value.as_table_mut() else {
                continue;
            };
            let category_path = format!("{categories_path}.{name}");
            let review = worker && crate::agent_categories::is_public_worker_category(name);
            retain_known(
                category,
                &category_path,
                if review {
                    WORKER_CATEGORY_KEYS
                } else {
                    CATEGORY_BINDING_KEYS
                },
                ignored,
            );
            strip_chain_entries(category, &category_path, "models", ignored);
            if review {
                strip_chain_entries(category, &category_path, "review_models", ignored);
            }
            if let Some(generation) = category
                .get_mut("generation")
                .and_then(toml::Value::as_table_mut)
            {
                retain_known(
                    generation,
                    &format!("{category_path}.generation"),
                    GENERATION_KEYS,
                    ignored,
                );
            }
        }
    }
}

fn strip_chain_entries(
    binding: &mut toml::value::Table,
    path: &str,
    key: &str,
    ignored: &mut Vec<String>,
) {
    let Some(models) = binding.get_mut(key).and_then(toml::Value::as_array_mut) else {
        return;
    };
    for (index, entry) in models.iter_mut().enumerate() {
        if let Some(entry) = entry.as_table_mut() {
            retain_known(
                entry,
                &format!("{path}.{key}[{index}]"),
                CHAIN_ENTRY_KEYS,
                ignored,
            );
        }
    }
}

fn validate_chain_entries(
    binding: &toml::value::Table,
    path: &str,
    key: &str,
) -> Result<(), ConfigError> {
    let Some(models) = binding.get(key).and_then(toml::Value::as_array) else {
        return Ok(());
    };
    for (index, entry) in models.iter().enumerate() {
        if let Some(entry) = entry.as_table() {
            check_keys(entry, &format!("{path}.{key}[{index}]"), CHAIN_ENTRY_KEYS)?;
        }
    }
    Ok(())
}

fn retain_known(
    table: &mut toml::value::Table,
    prefix: &str,
    allowed: &[&str],
    ignored: &mut Vec<String>,
) {
    table.retain(|key, _| {
        if allowed.contains(&key) {
            true
        } else {
            ignored.push(field_path(prefix, key));
            false
        }
    });
}

fn reject_plaintext_keys(
    table: &toml::value::Table,
    prefix: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    if let Some(key) = table
        .keys()
        .find(|key| !allowed.contains(&key.as_str()) && is_credential_like(key))
    {
        return Err(ConfigError::InvalidField {
            path: field_path(prefix, key),
            message: CREDENTIAL_MESSAGE.to_string(),
        });
    }
    Ok(())
}

fn validate_provider(profile: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    check_credential_scope_keys(profile, path, PROVIDER_KEYS)?;
    validate_api_key_env(profile, path)?;
    validate_credential(profile, path)?;
    validate_edit_tool(profile, path)?;
    validate_models(profile, path)
}

fn validate_models(profile: &toml::value::Table, profile_path: &str) -> Result<(), ConfigError> {
    let Some(value) = profile.get("models") else {
        return Ok(());
    };
    let models = value.as_array().ok_or_else(|| ConfigError::InvalidField {
        path: format!("{profile_path}.models"),
        message: "models must be an array".into(),
    })?;
    for (index, model) in models.iter().enumerate() {
        let path = format!("{profile_path}.models[{index}]");
        match model {
            toml::Value::String(_) => {}
            toml::Value::Table(table) => {
                check_keys(table, &path, MODEL_ENTRY_KEYS)?;
                check_price_tables(table, &path)?;
                validate_edit_tool(table, &path)?;
                validate_reasoning_replay(table, &path)?;
                validate_image_input(table, &path)?;
                if !table
                    .get("id")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|id| !id.trim().is_empty())
                {
                    return Err(ConfigError::InvalidField {
                        path: format!("{path}.id"),
                        message: "id must be a non-empty string".into(),
                    });
                }
                if table
                    .get("enabled")
                    .and_then(toml::Value::as_bool)
                    .is_none()
                {
                    return Err(ConfigError::InvalidField {
                        path: format!("{path}.enabled"),
                        message: "enabled must be a boolean".into(),
                    });
                }
                if let Some(kind) = table.get("kind")
                    && !crate::ModelKind::ALL
                        .iter()
                        .any(|known| kind.as_str() == Some(known.as_str()))
                {
                    return Err(ConfigError::InvalidField {
                        path: format!("{path}.kind"),
                        message: format!(
                            "kind must be one of: {}",
                            crate::ModelKind::ALL
                                .map(crate::ModelKind::as_str)
                                .join(", ")
                        ),
                    });
                }
            }
            _ => {
                return Err(ConfigError::InvalidField {
                    path,
                    message: "model must be a string or a table".into(),
                });
            }
        }
    }
    Ok(())
}

// 不正な値はデシリアライズでは config path を失うため、生テーブルで検査する。
fn validate_edit_tool(table: &toml::value::Table, prefix: &str) -> Result<(), ConfigError> {
    let Some(edit_tool) = table.get("edit_tool") else {
        return Ok(());
    };
    if edit_tool
        .as_str()
        .and_then(EditToolConfig::from_config_str)
        .is_some()
    {
        return Ok(());
    }
    Err(ConfigError::InvalidField {
        path: field_path(prefix, "edit_tool"),
        message: format!(
            "edit_tool must be one of: {}",
            EditToolConfig::ALL.map(EditToolConfig::as_str).join(", ")
        ),
    })
}

fn validate_reasoning_replay(table: &toml::value::Table, prefix: &str) -> Result<(), ConfigError> {
    let Some(value) = table.get("reasoning_replay") else {
        return Ok(());
    };
    if value
        .as_str()
        .and_then(ReasoningReplay::from_config_str)
        .is_some()
    {
        return Ok(());
    }
    Err(ConfigError::InvalidField {
        path: field_path(prefix, "reasoning_replay"),
        message: format!(
            "reasoning_replay must be one of: {}",
            ReasoningReplay::ALL.map(ReasoningReplay::as_str).join(", ")
        ),
    })
}

fn validate_image_input(table: &toml::value::Table, prefix: &str) -> Result<(), ConfigError> {
    if table.get("image_input").is_none_or(toml::Value::is_bool) {
        return Ok(());
    }
    Err(ConfigError::InvalidField {
        path: field_path(prefix, "image_input"),
        message: "image_input must be a boolean".into(),
    })
}

// api_key_env は credential と併用できず、空でない文字列でなければならない。
// デシリアライズ前に生テーブルで検査することで、エラーに完全な config path を載せる。
fn validate_api_key_env(
    profile: &toml::value::Table,
    profile_path: &str,
) -> Result<(), ConfigError> {
    let Some(api_key_env) = profile.get("api_key_env") else {
        return Ok(());
    };
    let path = format!("{profile_path}.api_key_env");
    if profile.contains_key("credential") {
        return Err(ConfigError::InvalidField {
            path,
            message: "mutually exclusive with `credential`; use one or the other".to_string(),
        });
    }
    match api_key_env.as_str() {
        Some(var) if !var.trim().is_empty() => Ok(()),
        _ => Err(ConfigError::InvalidField {
            path,
            message: "must be a non-empty environment variable name; \
                      use credential = { type = \"env\", var = \"...\" } for a reference"
                .to_string(),
        }),
    }
}

fn validate_credential(
    profile: &toml::value::Table,
    profile_path: &str,
) -> Result<(), ConfigError> {
    let Some(credential) = profile.get("credential").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    let Some(credential_type) = credential.get("type").and_then(toml::Value::as_str) else {
        return Ok(());
    };
    let credential_path = format!("{profile_path}.credential");
    match credential_type {
        "keyring" => check_credential_scope_keys(credential, &credential_path, KEYRING_KEYS),
        "env" => check_credential_scope_keys(credential, &credential_path, ENV_KEYS),
        _ => Ok(()),
    }
}

/// The Discord section: unknown keys and token-like keys are refused wherever a binding
/// could carry one, so a pasted secret never reaches the type layer.
fn validate_discord(root: &toml::value::Table) -> Result<(), ConfigError> {
    let Some(discord) = root.get("discord").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    check_keys(discord, "discord", DISCORD_KEYS)?;
    for (path, binding) in discord_tables(discord, "bindings", "discord.bindings") {
        check_binding_keys(binding, &path)?;
    }
    Ok(())
}

fn check_binding_keys(binding: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    reject_discord_secret_keys(binding, path, DISCORD_BINDING_KEYS)?;
    check_keys(binding, path, DISCORD_BINDING_KEYS)?;
    if let Some(credential) = binding.get("credential").and_then(toml::Value::as_table) {
        check_credential_scope_keys(
            credential,
            &format!("{path}.credential"),
            DISCORD_CREDENTIAL_KEYS,
        )?;
    }
    for kind in ["users", "roles"] {
        for (rule_path, rule) in discord_tables(binding, kind, &format!("{path}.{kind}")) {
            check_keys(rule, &rule_path, DISCORD_RULE_KEYS)?;
        }
    }
    for (guild_path, guild) in discord_tables(binding, "guilds", &format!("{path}.guilds")) {
        reject_discord_secret_keys(guild, &guild_path, DISCORD_GUILD_KEYS)?;
        check_keys(guild, &guild_path, DISCORD_GUILD_KEYS)?;
        for (rule_path, rule) in discord_tables(guild, "roles", &format!("{guild_path}.roles")) {
            check_keys(rule, &rule_path, DISCORD_RULE_KEYS)?;
        }
        for (channel_path, channel) in
            discord_tables(guild, "channels", &format!("{guild_path}.channels"))
        {
            reject_discord_secret_keys(channel, &channel_path, DISCORD_CHANNEL_KEYS)?;
            check_keys(channel, &channel_path, DISCORD_CHANNEL_KEYS)?;
        }
    }
    Ok(())
}

/// A key that reads like a pasted secret, in a binding a Discord settings load closes without
/// reading it.
pub(crate) fn reject_discord_secrets(
    table: &toml::value::Table,
    prefix: &str,
) -> Result<(), ConfigError> {
    reject_discord_secret_keys(table, prefix, &["credential"])
}

/// A Discord bot token has its own names, so any key that reads like a secret is refused
/// by name, not merely dropped as unknown.
fn reject_discord_secret_keys(
    table: &toml::value::Table,
    prefix: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    if let Some(key) = table.keys().find(|key| {
        !allowed.contains(&key.as_str())
            && (is_credential_like(key)
                || ["token", "secret", "password", "passphrase", "key"]
                    .iter()
                    .any(|word| key.to_ascii_lowercase().contains(word)))
    }) {
        return Err(ConfigError::InvalidField {
            path: field_path(prefix, key),
            message: "a Discord bot token must not be stored in config; keep it in the OS keyring and reference it with credential = { type = \"keyring\", service = \"evorch\", account = \"...\" }".to_string(),
        });
    }
    Ok(())
}

/// The tables one level below `parent[key]`, with their config paths.
fn discord_tables<'a>(
    parent: &'a toml::value::Table,
    key: &str,
    path: &str,
) -> Vec<(String, &'a toml::value::Table)> {
    parent
        .get(key)
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((format!("{path}.{name}"), value.as_table()?)))
        .collect()
}

fn strip_discord(
    root: &mut toml::value::Table,
    ignored: &mut Vec<String>,
) -> Result<(), ConfigError> {
    let Some(discord) = root.get_mut("discord").and_then(toml::Value::as_table_mut) else {
        return Ok(());
    };
    retain_known(discord, "discord", DISCORD_KEYS, ignored);
    let Some(bindings) = discord
        .get_mut("bindings")
        .and_then(toml::Value::as_table_mut)
    else {
        return Ok(());
    };
    for (name, binding) in bindings {
        let Some(binding) = binding.as_table_mut() else {
            continue;
        };
        let path = format!("discord.bindings.{name}");
        reject_discord_secret_keys(binding, &path, DISCORD_BINDING_KEYS)?;
        retain_known(binding, &path, DISCORD_BINDING_KEYS, ignored);
        if let Some(credential) = binding
            .get_mut("credential")
            .and_then(toml::Value::as_table_mut)
        {
            let credential_path = format!("{path}.credential");
            reject_discord_secret_keys(credential, &credential_path, DISCORD_CREDENTIAL_KEYS)?;
            retain_known(
                credential,
                &credential_path,
                DISCORD_CREDENTIAL_KEYS,
                ignored,
            );
        }
        for kind in ["users"] {
            let Some(rules) = binding.get_mut(kind).and_then(toml::Value::as_table_mut) else {
                continue;
            };
            for (id, rule) in rules {
                if let Some(rule) = rule.as_table_mut() {
                    retain_known(
                        rule,
                        &format!("{path}.{kind}.{id}"),
                        DISCORD_RULE_KEYS,
                        ignored,
                    );
                }
            }
        }
        strip_discord_guilds(binding, &path, ignored)?;
    }
    Ok(())
}

fn strip_discord_guilds(
    binding: &mut toml::value::Table,
    path: &str,
    ignored: &mut Vec<String>,
) -> Result<(), ConfigError> {
    let Some(guilds) = binding
        .get_mut("guilds")
        .and_then(toml::Value::as_table_mut)
    else {
        return Ok(());
    };
    for (guild_id, guild) in guilds {
        let Some(guild) = guild.as_table_mut() else {
            continue;
        };
        let guild_path = format!("{path}.guilds.{guild_id}");
        reject_discord_secret_keys(guild, &guild_path, DISCORD_GUILD_KEYS)?;
        retain_known(guild, &guild_path, DISCORD_GUILD_KEYS, ignored);
        if let Some(rules) = guild.get_mut("roles").and_then(toml::Value::as_table_mut) {
            for (id, rule) in rules {
                if let Some(rule) = rule.as_table_mut() {
                    retain_known(
                        rule,
                        &format!("{guild_path}.roles.{id}"),
                        DISCORD_RULE_KEYS,
                        ignored,
                    );
                }
            }
        }
        if let Some(channels) = guild
            .get_mut("channels")
            .and_then(toml::Value::as_table_mut)
        {
            for (id, channel) in channels {
                if let Some(channel) = channel.as_table_mut() {
                    let channel_path = format!("{guild_path}.channels.{id}");
                    reject_discord_secret_keys(channel, &channel_path, DISCORD_CHANNEL_KEYS)?;
                    retain_known(channel, &channel_path, DISCORD_CHANNEL_KEYS, ignored);
                }
            }
        }
    }
    Ok(())
}

fn validate_role_profiles(root: &toml::value::Table) -> Result<(), ConfigError> {
    let Some(profiles) = root.get("role_profiles").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (name, value) in profiles {
        let path = format!("role_profiles.{name}");
        if name == crate::DEFAULT_ROLE_PROFILE {
            return Err(ConfigError::InvalidField {
                path,
                message: "\"default\" is reserved for the top-level [agents] and [routing]".into(),
            });
        }
        if !crate::is_valid_role_profile_name(name) {
            return Err(ConfigError::InvalidField {
                path,
                message: "role profile names must match [a-z0-9_-]{1,64}".into(),
            });
        }
        let Some(profile) = value.as_table() else {
            continue;
        };
        check_keys(profile, &path, ROLE_PROFILE_KEYS)?;
        if let Some(routing) = profile.get("routing").and_then(toml::Value::as_table) {
            validate_routing(routing, &format!("{path}.routing"))?;
        }
        if let Some(agents) = profile.get("agents").and_then(toml::Value::as_table) {
            validate_agents(agents, &format!("{path}.agents"))?;
        }
    }
    Ok(())
}

fn validate_routing(routing: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    check_keys(routing, path, ROUTING_KEYS)?;
    if let Some(cooldown) = routing.get("cooldown").and_then(toml::Value::as_table) {
        check_keys(cooldown, &format!("{path}.cooldown"), COOLDOWN_KEYS)?;
    }
    if let Some(fallback) = routing.get("fallback").and_then(toml::Value::as_table) {
        check_keys(fallback, &format!("{path}.fallback"), FALLBACK_KEYS)?;
    }
    let Some(routes) = routing.get("routes").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (route, value) in routes {
        let Some(candidates) = value.as_array() else {
            continue;
        };
        for (index, candidate) in candidates.iter().enumerate() {
            let Some(candidate) = candidate.as_table() else {
                continue;
            };
            check_keys(
                candidate,
                &format!("{path}.routes.{route}[{index}]"),
                ROUTE_CANDIDATE_KEYS,
            )?;
        }
    }
    Ok(())
}

fn validate_agents(agents: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    check_keys(agents, path, AGENTS_KEYS)?;
    validate_role_bindings(agents, path, path)
}

fn validate_role_bindings(
    agents: &toml::value::Table,
    prefix: &str,
    agents_path: &str,
) -> Result<(), ConfigError> {
    for (role, value) in agents {
        let Some(binding) = value.as_table() else {
            continue;
        };
        let role_path = format!("{prefix}.{role}");
        if prefix == agents_path && role == "roles" {
            check_keys(binding, &role_path, ADDITIONAL_ROLE_KEYS)?;
            validate_role_bindings(binding, &role_path, agents_path)?;
            continue;
        }
        let worker = prefix == agents_path && role == "worker";
        check_keys(
            binding,
            &role_path,
            if worker {
                WORKER_BINDING_KEYS
            } else {
                ROLE_BINDING_KEYS
            },
        )?;
        validate_chain_entries(binding, &role_path, "models")?;
        validate_family_presets(binding, &role_path)?;
        if prefix != agents_path && matches!(role.as_str(), "compactor" | "image_generator") {
            reject_model_presets(binding, &role_path)?;
        }
        if worker {
            validate_chain_entries(binding, &role_path, "review_models")?;
        }
        if let Some(generation) = binding.get("generation").and_then(toml::Value::as_table) {
            check_keys(
                generation,
                &format!("{role_path}.generation"),
                GENERATION_KEYS,
            )?;
        }
        let categorized = if prefix == agents_path {
            matches!(role.as_str(), "orchestrator" | "worker" | "reviewer")
        } else {
            role == "advisor"
        };
        validate_role_categories(binding, &role_path, categorized.then_some(role.as_str()))?;
    }
    Ok(())
}

fn reject_model_presets(binding: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    let invalid = |field: &str| ConfigError::InvalidField {
        path: format!("{path}.{field}"),
        message: "this binding does not use model instruction presets".into(),
    };
    if binding.contains_key("family_presets") {
        return Err(invalid("family_presets"));
    }
    if let Some(models) = binding.get("models").and_then(toml::Value::as_array)
        && let Some(index) = models
            .iter()
            .position(|entry| entry.get("preset").is_some())
    {
        return Err(invalid(&format!("models[{index}].preset")));
    }
    Ok(())
}

fn validate_family_presets(binding: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    if let Some(families) = binding
        .get("family_presets")
        .and_then(toml::Value::as_table)
    {
        check_keys(
            families,
            &format!("{path}.family_presets"),
            crate::prompt_sources::FAMILY_NAMES,
        )?;
    }
    Ok(())
}

fn validate_role_categories(
    binding: &toml::value::Table,
    role_path: &str,
    categorized_role: Option<&str>,
) -> Result<(), ConfigError> {
    let Some(role) = categorized_role else {
        if !binding.contains_key("categories") {
            return Ok(());
        }
        return Err(ConfigError::InvalidField {
            path: format!("{role_path}.categories"),
            message: "categories are only allowed on worker, reviewer, advisor and orchestrator"
                .into(),
        });
    };
    let Some(categories) = binding.get("categories").and_then(toml::Value::as_table) else {
        return Ok(());
    };
    for (category, value) in categories {
        let category_path = format!("{role_path}.categories.{category}");
        if category_for_role(role, category).is_none() {
            return Err(ConfigError::InvalidField {
                path: category_path,
                message: format!(
                    "unknown category, expected one of: {}",
                    categories_for_role(role)
                        .map(|category| category.id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            });
        }
        let Some(category_binding) = value.as_table() else {
            continue;
        };
        let review =
            role == "worker" && crate::agent_categories::is_public_worker_category(category);
        check_keys(
            category_binding,
            &category_path,
            if review {
                WORKER_CATEGORY_KEYS
            } else {
                CATEGORY_BINDING_KEYS
            },
        )?;
        validate_chain_entries(category_binding, &category_path, "models")?;
        validate_family_presets(category_binding, &category_path)?;
        if role == "reviewer" && category == CategoryId::ToolExecution.as_str() {
            reject_model_presets(category_binding, &category_path)?;
        }
        if review {
            validate_chain_entries(category_binding, &category_path, "review_models")?;
        }
        if let Some(generation) = category_binding
            .get("generation")
            .and_then(toml::Value::as_table)
        {
            check_keys(
                generation,
                &format!("{category_path}.generation"),
                GENERATION_KEYS,
            )?;
        }
    }
    Ok(())
}

fn validate_section(
    root: &toml::value::Table,
    section: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    let Some(table) = root.get(section).and_then(toml::Value::as_table) else {
        return Ok(());
    };
    check_keys(table, section, allowed)
}

fn check_price_tables(model: &toml::value::Table, path: &str) -> Result<(), ConfigError> {
    if let Some(fast) = model.get("fast_price").and_then(toml::Value::as_table) {
        check_keys(fast, &format!("{path}.fast_price"), FAST_PRICE_KEYS)?;
    }
    for (index, tier) in model
        .get("price_tiers")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some(tier) = tier.as_table() {
            check_keys(
                tier,
                &format!("{path}.price_tiers[{index}]"),
                PRICE_TIER_KEYS,
            )?;
        }
    }
    Ok(())
}

fn retain_price_tables(model: &mut toml::value::Table, path: &str, ignored: &mut Vec<String>) {
    if let Some(fast) = model
        .get_mut("fast_price")
        .and_then(toml::Value::as_table_mut)
    {
        retain_known(
            fast,
            &format!("{path}.fast_price"),
            FAST_PRICE_KEYS,
            ignored,
        );
    }
    for (index, tier) in model
        .get_mut("price_tiers")
        .and_then(toml::Value::as_array_mut)
        .into_iter()
        .flatten()
        .enumerate()
    {
        if let Some(tier) = tier.as_table_mut() {
            retain_known(
                tier,
                &format!("{path}.price_tiers[{index}]"),
                PRICE_TIER_KEYS,
                ignored,
            );
        }
    }
}

fn check_keys(
    table: &toml::value::Table,
    prefix: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    for key in table.keys() {
        if allowed.contains(&key.as_str()) {
            continue;
        }
        return Err(ConfigError::InvalidField {
            path: field_path(prefix, key),
            message: format!("unknown field, expected one of: {}", allowed.join(", ")),
        });
    }
    Ok(())
}

fn check_credential_scope_keys(
    table: &toml::value::Table,
    prefix: &str,
    allowed: &[&str],
) -> Result<(), ConfigError> {
    if let Some(key) = table
        .keys()
        .find(|key| !allowed.contains(&key.as_str()) && is_credential_like(key))
    {
        return Err(ConfigError::InvalidField {
            path: field_path(prefix, key),
            message: CREDENTIAL_MESSAGE.to_string(),
        });
    }
    check_keys(table, prefix, allowed)
}

fn field_path(prefix: &str, key: &str) -> String {
    if prefix.is_empty() {
        key.to_string()
    } else {
        format!("{prefix}.{key}")
    }
}

fn is_credential_like(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    CREDENTIAL_LIKE_KEYS.contains(&normalized.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_like_normalization_matches_ascii_case_and_hyphen() {
        // Given: 大文字とハイフンを含む credential-like key
        // When: denylist と照合する
        // Then: 正規化後の api_key として検出される
        assert!(is_credential_like("API-KEY"));
    }

    #[test]
    fn credential_field_itself_is_not_credential_like() {
        // Given: 安全な参照オブジェクトを格納する credential key
        // When: denylist と照合する
        // Then: 平文 credential-like key とは判定されない
        assert!(!is_credential_like("credential"));
    }

    #[test]
    fn unknown_fields_are_removed_without_exposing_values() {
        let mut merged: toml::Value = toml::from_str(
            "[agents.roles.librarian]\nmodels = [{ route = 'secret-value' }]\n[diagnostics]\nunknown = 'secret-value'\n",
        )
        .expect("TOML");
        let ignored =
            remove_unknown_fields(&mut merged).expect("unknown fields are safe to ignore");
        assert_eq!(ignored, ["agents.roles.librarian", "diagnostics.unknown"]);
        assert!(!format!("{ignored:?}").contains("secret-value"));
        validate_strict(&merged).expect("remaining fields are valid");
    }

    #[test]
    fn routing_candidate_error_contains_indexed_path() {
        // Given: routing candidate に未知の weight key があるマージ済み設定
        let merged: toml::Value =
            toml::from_str("[[routing.routes.fast]]\nprofile = \"p\"\nweight = 3\n")
                .expect("routing 設定を解析できる");

        // When: strict validation を実行する
        let error = validate_strict(&merged).expect_err("未知キーは拒否される");

        // Then: route 名と候補 index を含む完全な path になる
        assert!(error.to_string().contains("routing.routes.fast[0].weight"));
    }

    #[test]
    fn routing_cooldown_accepts_known_keys_and_rejects_unknown() {
        // Given: 既知のキーだけの cooldown と、未知キーを含む cooldown
        let known: toml::Value =
            toml::from_str("[routing.cooldown]\nquota_secs = 60\nrate_limit_secs = 5\n")
                .expect("TOML");
        let unknown: toml::Value =
            toml::from_str("[routing.cooldown]\nauth_secs = 60\n").expect("TOML");

        // When / Then: 既知キーは通り、未知キーは完全な path で拒否される
        validate_strict(&known).expect("既知キーは有効");
        let error = validate_strict(&unknown).expect_err("未知キーは拒否される");
        assert!(error.to_string().contains("routing.cooldown.auth_secs"));
    }
}
