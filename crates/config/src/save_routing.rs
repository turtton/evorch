//! `routing` セクションの安全な書き戻し。

use std::path::Path;

use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::{AgentsConfig, ConfigError, RoutingConfig};

pub(crate) fn append_initial_routes(
    before: &str,
    additions: &std::collections::BTreeMap<String, crate::RouteCandidateConfig>,
) -> Result<String, ConfigError> {
    let invalid = |path: &str, message: &str| ConfigError::InvalidField {
        path: path.into(),
        message: message.into(),
    };
    let doc = before.parse::<DocumentMut>().map_err(|_| {
        invalid(
            "routing",
            "Edit config.toml locally before adding initial routes.",
        )
    })?;
    if doc.get("version").and_then(Item::as_integer) != Some(i64::from(crate::CURRENT_VERSION)) {
        return Err(invalid(
            "version",
            "Update config.toml to the current version locally first.",
        ));
    }
    let routing = doc.get("routing").and_then(Item::as_table_like);
    let routes = routing
        .and_then(|routing| routing.get("routes"))
        .and_then(Item::as_table_like);
    let mut text = before.to_owned();
    for (role, candidate) in additions {
        if !crate::binding_change::INITIAL_ROLES.contains(&role.as_str())
            || routes.is_some_and(|routes| routes.contains_key(role))
            || candidate
                != &(crate::RouteCandidateConfig {
                    profile: candidate.profile.clone(),
                    model: candidate.model.clone(),
                    ..Default::default()
                })
        {
            return Err(invalid(
                "routing.routes",
                "Initial routing can only add missing default role routes.",
            ));
        }
        // Append explicit tables so the original bytes, including trivia and dotted
        // keys, are never serialized again. Inline ancestors will fail the parse.
        use std::fmt::Write as _;
        let profile = toml_edit::Value::from(candidate.profile.as_str());
        let _ = write!(text, "\n\n[[routing.routes.{role}]]\nprofile = {profile}\n");
        if let Some(model) = &candidate.model {
            let model = toml_edit::Value::from(model.as_str());
            let _ = writeln!(text, "model = {model}");
        }
    }
    text.parse::<DocumentMut>().map_err(|_| {
        invalid(
            "routing.routes",
            "This table cannot be extended without rewriting it. Edit config.toml locally.",
        )
    })?;
    Ok(text)
}

/// 他セクションのコメントを保持し、候補をフォールバック順で保存する。
pub fn save_routing(path: &Path, routing: &RoutingConfig) -> Result<(), ConfigError> {
    let mut doc = super::save::read_document(path)?;
    doc.insert("routing", Item::Table(routing_document_table(routing)));
    super::save::write_document(path, &doc)
}

/// routing セクションと agents セクションを同一ドキュメントで置換し、1回の atomic write で保存する。
///
/// GUI の route rename 保存で使用する。agents 側の参照更新
/// ([`rename_route_refs`](crate::types::agents::rename_route_refs)) は呼び出し側が適用済みの値を渡すこと。
/// 対象セクション以外の TOML 表現 (コメントを含む) は保持する。
pub fn save_routing_and_agents(
    path: &Path,
    routing: &RoutingConfig,
    agents: &AgentsConfig,
) -> Result<(), ConfigError> {
    let mut doc = super::save::read_document(path)?;
    doc.insert("routing", Item::Table(routing_document_table(routing)));
    doc.insert(
        "agents",
        Item::Table(super::save_agents::agents_document_table(agents)),
    );
    super::save::write_document(path, &doc)
}

pub(crate) fn routing_document_table(routing: &RoutingConfig) -> Table {
    let mut routes = Table::new();
    for (name, candidates) in &routing.routes {
        let mut tables = ArrayOfTables::new();
        for candidate in candidates {
            let mut table = Table::new();
            table.insert("profile", value(candidate.profile.as_str()));
            if let Some(model) = &candidate.model {
                table.insert("model", value(model.as_str()));
            }
            if candidate.auto {
                table.insert("auto", value(true));
            }
            if !candidate.speed.is_default() {
                table.insert("speed", value(candidate.speed.as_str()));
            }
            if !candidate.daybreak.is_default() {
                table.insert("daybreak", value(candidate.daybreak.as_str()));
            }
            tables.push(table);
        }
        if candidates.is_empty() {
            routes.insert(name, value(toml_edit::Array::new()));
        } else {
            routes.insert(name, Item::ArrayOfTables(tables));
        }
    }
    let mut table = Table::new();
    table.insert("routes", Item::Table(routes));
    if !routing.cooldown.is_default() {
        let mut cooldown = Table::new();
        cooldown.insert(
            "quota_secs",
            value(saturating_i64(routing.cooldown.quota_secs)),
        );
        cooldown.insert(
            "rate_limit_secs",
            value(saturating_i64(routing.cooldown.rate_limit_secs)),
        );
        table.insert("cooldown", Item::Table(cooldown));
    }
    if !routing.fallback.is_default() {
        let mut fallback = Table::new();
        fallback.insert(
            "max_retry_after_wait_secs",
            value(saturating_i64(routing.fallback.max_retry_after_wait_secs)),
        );
        table.insert("fallback", Item::Table(fallback));
    }
    table
}

fn saturating_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}
