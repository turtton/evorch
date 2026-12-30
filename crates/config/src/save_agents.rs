//! `agents` セクションの安全な書き戻し。

use std::collections::BTreeMap;
use std::path::Path;

use toml_edit::{Array, InlineTable, Item, Table, value};

use crate::ConfigError;
use crate::types::agents::{
    AgentsConfig, CategoryBindingConfig, ChainEntryConfig, ChainWhenUnavailable,
    GenerationOverridesConfig, RoleBindingConfig,
};

/// agents セクションを置き換え、ロールとカテゴリのバインディングを保存する。
///
/// 対象セクション以外の TOML 表現 (コメントを含む) は保持し、保存結果は
/// strict 検証を通過させる。
pub fn save_agent_bindings(path: &Path, agents: &AgentsConfig) -> Result<(), ConfigError> {
    let mut doc = super::save::read_document(path)?;
    doc.insert("agents", Item::Table(agents_document_table(agents)));
    super::save::write_document(path, &doc)
}

/// ロール・カテゴリ・追加ロールを含む agents セクションを構築する。
pub(crate) fn agents_document_table(agents: &AgentsConfig) -> Table {
    let mut agents_table = Table::new();
    let orchestrator =
        categorized_table(&agents.orchestrator.base, &agents.orchestrator.categories);
    if !orchestrator.is_empty() {
        agents_table.insert("orchestrator", Item::Table(orchestrator));
    }
    insert_binding(&mut agents_table, "explorer", &agents.explorer);

    let mut worker = binding_table(&agents.worker.base);
    insert_chain(&mut worker, "review_models", &agents.worker.review_models);
    if !agents.worker.categories.is_empty() {
        let mut categories = Table::new();
        for (name, binding) in &agents.worker.categories {
            let mut table = category_table(&binding.binding);
            insert_chain(&mut table, "review_models", &binding.review_models);
            categories.insert(name, Item::Table(table));
        }
        worker.insert("categories", Item::Table(categories));
    }
    if !worker.is_empty() {
        agents_table.insert("worker", Item::Table(worker));
    }
    let reviewer = categorized_table(&agents.reviewer.base, &agents.reviewer.categories);
    if !reviewer.is_empty() {
        agents_table.insert("reviewer", Item::Table(reviewer));
    }

    let mut roles = Table::new();
    for (name, binding, categories) in [
        ("web_researcher", &agents.roles.web_researcher, None),
        ("planner", &agents.roles.planner, None),
        (
            "advisor",
            &agents.roles.advisor.base,
            Some(&agents.roles.advisor.categories),
        ),
        ("multimodal_looker", &agents.roles.multimodal_looker, None),
        ("evaluator", &agents.roles.evaluator, None),
        ("compactor", &agents.roles.compactor, None),
        ("image_generator", &agents.roles.image_generator, None),
    ] {
        let table = match categories {
            Some(categories) => categorized_table(binding, categories),
            None => binding_table(binding),
        };
        if !table.is_empty() {
            roles.insert(name, Item::Table(table));
        }
    }
    if !roles.is_empty() {
        agents_table.insert("roles", Item::Table(roles));
    }
    agents_table
}

/// ロール直下のバインディングと、あればカテゴリ別のバインディングを 1 つのテーブルにする。
fn categorized_table(
    base: &RoleBindingConfig,
    categories: &BTreeMap<String, CategoryBindingConfig>,
) -> Table {
    let mut table = binding_table(base);
    if !categories.is_empty() {
        let mut items = Table::new();
        for (name, binding) in categories {
            items.insert(name, Item::Table(category_table(binding)));
        }
        table.insert("categories", Item::Table(items));
    }
    table
}

fn insert_binding(table: &mut Table, name: &str, binding: &RoleBindingConfig) {
    let binding_table = binding_table(binding);
    if !binding_table.is_empty() {
        table.insert(name, Item::Table(binding_table));
    }
}

fn binding_table(binding: &RoleBindingConfig) -> Table {
    let mut table = Table::new();
    insert_chain(&mut table, "models", &binding.models);
    if let Some(preset) = &binding.preset {
        table.insert("preset", value(preset.as_str()));
    }
    insert_family_presets(&mut table, &binding.family_presets);
    insert_generation(&mut table, &binding.generation);
    table
}

fn category_table(binding: &CategoryBindingConfig) -> Table {
    let mut table = Table::new();
    insert_chain(&mut table, "models", &binding.models);
    if let Some(preset) = &binding.preset {
        table.insert("preset", value(preset.as_str()));
    }
    insert_family_presets(&mut table, &binding.family_presets);
    insert_generation(&mut table, &binding.generation);
    table
}

fn insert_family_presets(table: &mut Table, presets: &std::collections::BTreeMap<String, String>) {
    if !presets.is_empty() {
        let mut inline = InlineTable::new();
        for (family, preset) in presets {
            inline.insert(family, preset.as_str().into());
        }
        table.insert("family_presets", value(inline));
    }
}

/// チェーンを `models = [{ route = "...", reasoning_effort = "..." }]` の形で書く。空なら省略する。
fn insert_chain(table: &mut Table, key: &str, models: &[ChainEntryConfig]) {
    if models.is_empty() {
        return;
    }
    let mut entries = Array::new();
    for entry in models {
        let mut inline = InlineTable::new();
        inline.insert("route", entry.route.as_str().into());
        if let Some(effort) = &entry.reasoning_effort {
            inline.insert("reasoning_effort", effort.as_str().into());
        }
        if let Some(preset) = &entry.preset {
            inline.insert("preset", preset.as_str().into());
        }
        if entry.when_unavailable == ChainWhenUnavailable::NextPool {
            inline.insert("when_unavailable", "next-pool".into());
        }
        entries.push(inline);
    }
    table.insert(key, value(entries));
}

fn insert_generation(table: &mut Table, generation: &GenerationOverridesConfig) {
    let mut overrides = Table::new();
    if let Some(temperature) = generation.temperature {
        overrides.insert("temperature", value(temperature));
    }
    if let Some(max_tokens) = generation.max_tokens {
        overrides.insert("max_tokens", value(i64::from(max_tokens)));
    }
    if !overrides.is_empty() {
        table.insert("generation", Item::Table(overrides));
    }
}
