//! 読み込んだ設定値のバージョン間マイグレーション (ADR 0014)。
//!
use crate::error::ConfigError;
use crate::merge::deep_merge;
use crate::types::{CURRENT_VERSION, MetricsConfig};

mod chains;
mod roles;

pub(crate) use roles::Layer;

type MigrationResult = Result<toml::Value, ConfigError>;

/// バージョン間の変換関数列。
///
/// インデックス `i` の関数は v`(i + 1)` から v`(i + 2)` へ変換する。
const MIGRATIONS: &[fn(toml::Value) -> MigrationResult] = &[migrate_v1_to_v2, migrate_v2_to_v3];

/// 単独の設定値を移行し、遅延した Advisor の暗黙 route も解決する。
/// 保存時はファイル単体で完結させ、レイヤー読み込み時は [`run_layer`] を使う。
pub fn run(value: toml::Value) -> Result<toml::Value, ConfigError> {
    Ok(run_layer(value)?.finish())
}

/// 読み込んだ 1 ファイル分の設定値を現在のスキーマへマイグレーションする。
///
/// ファイル単位・マージ前 (deep_merge の直前) にかならず通すシームであり、
/// `version` キーは次の規則で扱う:
///
/// - ルートがテーブルでない、または `version` キーが存在しない場合は
///   現行バージョン ([`CURRENT_VERSION`]) とみなし、バージョン間変換を省略する。
///   旧キー・ロール名の正規化は引き続き行う。
/// - `version` が [`CURRENT_VERSION`] より大きい場合は
///   [`ConfigError::UnsupportedVersion`] を返す。
/// - 過去のバージョンの場合は、対応する変換を順に適用する。
///
/// v1 → v2 は `[metrics]` セクションを追加する。既存の `[metrics]` 値は維持し、
/// 未指定のキーだけを [`MetricsConfig::default`] の値で補完する。
/// v2 → v3 はロールの `logical_model` と route 候補の `reasoning_effort` を
/// ロールのチェーン (`models`) へ移す (ADR 0030)。`version` のないファイルも
/// 旧形式のキーを持ちうるため、この変換は version に関わらず適用する。
/// 変換列のインデックス `i` は v`(i + 1)` → v`(i + 2)` に対応する。
///
/// # Errors
///
/// - `version` キーが 0 以上の整数として読み取れない場合
///   ([`ConfigError::Migration`])。
/// - `version` が [`CURRENT_VERSION`] より大きい場合
///   ([`ConfigError::UnsupportedVersion`])。
pub(crate) fn run_layer(value: toml::Value) -> Result<Layer, ConfigError> {
    run_layer_of(value, false)
}

/// [`run_layer`] for a file that the main file includes. What the migration says about the
/// file is counted, not quoted: the field paths and route names it would give come from a file
/// that is not the main one.
pub(crate) fn run_included_layer(value: toml::Value) -> Result<Layer, ConfigError> {
    run_layer_of(value, true)
}

fn run_layer_of(value: toml::Value, included: bool) -> Result<Layer, ConfigError> {
    let version = match value.as_table().and_then(|table| table.get("version")) {
        None => CURRENT_VERSION,
        Some(raw_version) => match raw_version
            .as_integer()
            .and_then(|raw| u32::try_from(raw).ok())
        {
            Some(version) => version,
            None => {
                return Err(ConfigError::Migration(
                    "version key must be a non-negative integer".to_owned(),
                ));
            }
        },
    };

    if version > CURRENT_VERSION {
        return Err(ConfigError::UnsupportedVersion {
            found: version,
            current: CURRENT_VERSION,
        });
    }
    if version == 0 {
        return Err(ConfigError::Migration(
            "version key must be at least 1".to_string(),
        ));
    }

    let migrations = &MIGRATIONS[version as usize - 1..];
    let mut migrated = value;
    for migration in migrations {
        migrated = migration(migrated)?;
    }
    let removed = remove_role_reasoning_effort(&mut migrated);
    if included {
        if !removed.is_empty() {
            tracing::warn!(
                count = removed.len(),
                "ignoring removed config fields in an included file; set reasoning_effort on agents.*.models entries"
            );
        }
    } else {
        for path in removed {
            tracing::warn!(
                field = %path,
                "ignoring removed config field; set reasoning_effort on agents.*.models entries"
            );
        }
    }
    let chains = chains::move_to_chains(&mut migrated);
    if included {
        if !chains.warnings.is_empty() {
            tracing::warn!(
                count = chains.warnings.len(),
                "migrated an included file to role model chains; see the migration notes for what moved"
            );
        }
    } else {
        for warning in chains.warnings {
            tracing::warn!(%warning, "migrated config to role model chains");
        }
    }

    if let Some(table) = migrated.as_table_mut() {
        table.insert(
            "version".to_string(),
            toml::Value::Integer(CURRENT_VERSION.into()),
        );
    }
    Ok(Layer::migrated(migrated, chains.implicit_oracle))
}

/// v1 の設定へ v2 で追加された metrics 既定値を補完する。
///
/// 既存の `[metrics]` テーブルは既定値へ深マージするため、ユーザが指定したキーを
/// 優先しながら、未指定のキーのみを追加する。
///
/// # Errors
///
/// [`MetricsConfig::default`] の TOML への直列化または再パースに失敗した場合に
/// [`ConfigError::Migration`] を返す。型定義が TOML 往復可能である限り発生しない。
fn migrate_v1_to_v2(mut value: toml::Value) -> Result<toml::Value, ConfigError> {
    let serialized = toml::to_string(&MetricsConfig::default()).map_err(|err| {
        ConfigError::Migration(format!("failed to serialize default metrics config: {err}"))
    })?;
    let default_metrics: toml::Value = toml::from_str(serialized.as_str()).map_err(|err| {
        ConfigError::Migration(format!("failed to parse default metrics config: {err}"))
    })?;

    let table = value.as_table_mut().ok_or_else(|| {
        ConfigError::Migration("versioned config root must be a table".to_string())
    })?;
    let metrics = table
        .remove("metrics")
        .map_or(default_metrics.clone(), |existing| {
            deep_merge(default_metrics, existing)
        });
    table.insert("metrics".to_string(), metrics);
    table.insert("version".to_string(), toml::Value::Integer(2));
    Ok(value)
}

/// v3 の version を付ける。中身の変換は [`chains::move_to_chains`] が version に関わらず行う。
#[allow(clippy::unnecessary_wraps)]
fn migrate_v2_to_v3(mut value: toml::Value) -> Result<toml::Value, ConfigError> {
    if let Some(table) = value.as_table_mut() {
        table.insert("version".to_string(), toml::Value::Integer(3));
    }
    Ok(value)
}

/// ロール割り当てから廃止された `generation.reasoning_effort` を取り除き、削除したパスを返す。
///
/// 推論強度はロールのチェーンの要素ごとに指定する。キーの削除だけでスキーマの
/// 意味が変わらないため version は据え置き、version の有無に関わらず適用する。
fn remove_role_reasoning_effort(value: &mut toml::Value) -> Vec<String> {
    let mut removed = Vec::new();
    let Some(agents) = value.get_mut("agents").and_then(toml::Value::as_table_mut) else {
        return removed;
    };
    for (role, binding) in agents.iter_mut() {
        if role == "roles" {
            if let Some(roles) = binding.as_table_mut() {
                for (name, binding) in roles.iter_mut() {
                    remove_generation_effort(
                        binding,
                        &format!("agents.roles.{name}"),
                        &mut removed,
                    );
                }
            }
            continue;
        }
        remove_generation_effort(binding, &format!("agents.{role}"), &mut removed);
        if let Some(categories) = binding
            .get_mut("categories")
            .and_then(toml::Value::as_table_mut)
        {
            for (category, binding) in categories.iter_mut() {
                remove_generation_effort(
                    binding,
                    &format!("agents.{role}.categories.{category}"),
                    &mut removed,
                );
            }
        }
    }
    removed
}

fn remove_generation_effort(binding: &mut toml::Value, path: &str, removed: &mut Vec<String>) {
    if binding
        .get_mut("generation")
        .and_then(toml::Value::as_table_mut)
        .and_then(|generation| generation.remove("reasoning_effort"))
        .is_some()
    {
        removed.push(format!("{path}.generation.reasoning_effort"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: metrics セクションを持たないバージョン 1 の設定値 / When: マイグレーションする
    // Then: バージョン 2 と既定の metrics テーブルを持つ値になる
    #[test]
    fn v1_migration_adds_default_metrics() {
        let migrated = run(toml::toml! {
            version = 1
        }
        .into())
        .expect("バージョン 1 の設定を移行できる");

        assert_eq!(
            migrated.get("version").and_then(toml::Value::as_integer),
            Some(CURRENT_VERSION.into())
        );
        let metrics = migrated
            .get("metrics")
            .and_then(toml::Value::as_table)
            .expect("metrics テーブルが追加される");
        assert_eq!(
            metrics.get("enabled").and_then(toml::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            metrics
                .get("retention_days")
                .and_then(toml::Value::as_integer),
            Some(90)
        );
    }

    // Given: ロール・カテゴリ・追加ロールに旧 reasoning_effort を持つ version 無しの設定
    // When: マイグレーションする
    // Then: reasoning_effort だけが取り除かれ、他の generation 値は残る
    #[test]
    fn removes_role_reasoning_effort_regardless_of_version() {
        let migrated = run(toml::toml! {
            [agents.worker.generation]
            temperature = 0.2
            reasoning_effort = "high"
            [agents.reviewer.categories.plan-review.generation]
            reasoning_effort = "low"
            [agents.roles.planner.generation]
            reasoning_effort = "medium"
            [routing.routes]
            worker = [{ profile = "main", reasoning_effort = "xhigh" }]
        }
        .into())
        .expect("旧キーを含む設定を移行できる");

        let agents = migrated.get("agents").expect("agents が残る");
        let worker = &agents["worker"]["generation"];
        assert_eq!(
            worker.get("temperature").and_then(toml::Value::as_float),
            Some(0.2)
        );
        assert!(worker.get("reasoning_effort").is_none());
        assert!(
            agents["reviewer"]["categories"]["plan-review"]["generation"]
                .get("reasoning_effort")
                .is_none()
        );
        assert!(
            agents["roles"]["planner"]["generation"]
                .get("reasoning_effort")
                .is_none()
        );
        assert!(
            migrated["routing"]["routes"]["worker"][0]
                .get("reasoning_effort")
                .is_none()
        );
        assert_eq!(
            agents["worker"]["models"][0]
                .get("reasoning_effort")
                .and_then(toml::Value::as_str),
            Some("xhigh")
        );
    }
}
