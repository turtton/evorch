//! プロジェクトルールの公開スナップショット API。

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use providers::Usage;

use super::budget::injection_budget_bytes;
use super::discovery::{chain_for_target, union_targets};
use super::frontmatter::{body_without_frontmatter, parse_frontmatter};
use super::injections::{self, PreparedRuleInjection, ProjectRuleInjections};
use super::matcher::matches;
use super::render::render_under;
use super::session::RulesSession;
use super::source::RulesSource;
use super::types::{
    ProjectTrust, ResolvedRule, RuleKind, RuleMeta, RuleScope, RuleSourceFile, RulesError,
};

/// Rule files read from the project root at startup, in injection order. A later file
/// keeps its place under a tight budget before an earlier one (see `render_items`).
/// `AGENTS.local.md` is the uncommitted, per-checkout companion of `AGENTS.md`.
const PROJECT_ROOT_RULE_FILES: [&str; 2] = ["AGENTS.md", "AGENTS.local.md"];

/// run 開始時に常時適用ルールのスナップショットを生成する。
pub fn startup_snapshot(
    source: &RulesSource,
    active_root: Option<&Path>,
    last_usage: Option<&Usage>,
    estimated_history_bytes: u64,
) -> Option<String> {
    prepare_startup(source, active_root, last_usage, estimated_history_bytes).map(|p| p.text)
}

pub(crate) fn prepare_startup(
    source: &RulesSource,
    active_root: Option<&Path>,
    last_usage: Option<&Usage>,
    estimated_history_bytes: u64,
) -> Option<PreparedRuleInjection> {
    let mut markers = Vec::new();
    let mut rules = user_startup_rules(source, &mut markers);
    if source.trust == ProjectTrust::Approved
        && let Some(root) = active_root
    {
        rules.extend(project_root_rules(root, &mut markers));
    }
    if let Some(rule) = user_agents_rule(source, &mut markers) {
        rules.push(rule);
    }
    injections::prepare(
        rules,
        markers,
        injection_budget_bytes(&source.settings, last_usage, estimated_history_bytes),
        &ProjectRuleInjections::default(),
    )
}

/// [`startup_snapshot`] が読む候補ファイルと、その採否。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupRuleFile {
    /// 候補ファイルのパス。
    pub path: PathBuf,
    /// `None` なら採用、`Some` なら除外理由。
    pub excluded: Option<StartupRuleExclusion>,
}

/// startup rules から候補ファイルが除外される理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupRuleExclusion {
    /// project が未承認のため project AGENTS.md を読まない。
    ProjectUntrusted,
}

/// [`startup_snapshot`] と同じ採否規則で、存在する候補ファイルを列挙する (検査用)。
///
/// ファイルの読み込み・frontmatter 検証は行わないため、読み込み失敗の診断は
/// [`startup_snapshot`] の marker 側にのみ現れる。
pub fn startup_rule_files(
    source: &RulesSource,
    active_root: Option<&Path>,
) -> Vec<StartupRuleFile> {
    let mut files = Vec::new();
    if let Some(directory) = source.user_rules_dir.as_deref() {
        files.extend(
            direct_markdown_files(directory)
                .unwrap_or_default()
                .into_iter()
                .map(|path| StartupRuleFile {
                    path,
                    excluded: None,
                }),
        );
    }
    if let Some(root) = active_root {
        for name in PROJECT_ROOT_RULE_FILES {
            let path = root.join(name);
            if path.is_file() {
                files.push(StartupRuleFile {
                    path,
                    excluded: (source.trust != ProjectTrust::Approved)
                        .then_some(StartupRuleExclusion::ProjectUntrusted),
                });
            }
        }
    }
    if let Some(path) = source.user_agents_md.as_deref()
        && path.is_file()
    {
        files.push(StartupRuleFile {
            path: path.to_path_buf(),
            excluded: None,
        });
    }
    files
}

/// 成功したツール呼び出しの対象パスに適用されるルールを再読して生成する。
pub fn after_successful_tools(session: &mut RulesSession, targets: &[PathBuf]) -> Option<String> {
    prepare_after_successful_tools(session, targets, &ProjectRuleInjections::default())
        .map(|p| p.text)
}

pub(crate) fn prepare_after_successful_tools(
    session: &RulesSession,
    targets: &[PathBuf],
    injected: &ProjectRuleInjections,
) -> Option<PreparedRuleInjection> {
    if session.source.trust != ProjectTrust::Approved || targets.is_empty() {
        return None;
    }
    let root = session.active_root.as_deref()?;
    let mut markers = Vec::new();
    let mut chains = Vec::new();
    let mut target_paths = Vec::new();
    for target in targets {
        match chain_for_target(root, target) {
            Ok(chain) => chains.push(chain),
            Err(error) => disable(&error, &mut markers),
        }
        if let Some(relative) = lexical_relative(root, target) {
            target_paths.push(relative);
        }
    }
    // The root files read at startup are re-read as well, so an edit reaches the run like
    // an edit of `AGENTS.md` does. They keep their startup place right after the root
    // `AGENTS.md`, so deeper rules still win a tight budget.
    let root_sources = if chains.is_empty() {
        Vec::new()
    } else {
        project_root_sources(root, &mut markers)
    };
    let mut sources = union_targets(chains);
    let mut at = sources.partition_point(|known| known.depth == 0);
    for source in root_sources {
        if !sources
            .iter()
            .any(|known| known.canonical_path == source.canonical_path)
        {
            sources.insert(at, source);
            at += 1;
        }
    }
    let mut resolved = Vec::new();
    for source in sources {
        match resolve_for_targets(source, &target_paths) {
            Ok(Some(rule)) => resolved.push(rule),
            Ok(None) => {}
            Err(error) => disable(&error, &mut markers),
        }
    }
    injections::prepare(
        resolved,
        markers,
        injection_budget_bytes(&session.source.settings, session.last_usage.as_ref(), 0),
        injected,
    )
}

/// The injection budget for rules appended after this run's latest request.
pub(crate) fn injection_budget(session: &RulesSession) -> u64 {
    injection_budget_bytes(&session.source.settings, session.last_usage.as_ref(), 0)
}

/// Rules for `targets` inside the allowed directory `root` (ADR 0032), the directory
/// acting as the rule root. Files in `injected` are skipped; the second value lists
/// the files whose bodies the block includes, so omitted ones are retried later.
pub(crate) fn allowed_directory_rules(
    root: &Path,
    targets: &[PathBuf],
    injected: &BTreeSet<PathBuf>,
    header: &str,
    budget: u64,
) -> (Option<String>, Vec<PathBuf>) {
    let mut markers = Vec::new();
    let mut chains = Vec::new();
    let mut target_paths = Vec::new();
    for target in targets {
        match chain_for_target(root, target) {
            Ok(chain) => chains.push(chain),
            Err(error) => disable(&error, &mut markers),
        }
        if let Some(relative) = lexical_relative(root, target) {
            target_paths.push(relative);
        }
    }
    let mut resolved = Vec::new();
    for source in union_targets(chains) {
        if injected.contains(&source.canonical_path) {
            continue;
        }
        match resolve_for_targets(source, &target_paths) {
            Ok(Some(mut rule)) => {
                rule.source.rel_path = root.join(&rule.source.rel_path).display().to_string();
                resolved.push(rule);
            }
            Ok(None) => {}
            Err(error) => disable(&error, &mut markers),
        }
    }
    if resolved.is_empty() && markers.is_empty() {
        return (None, Vec::new());
    }
    let mut seen = HashSet::new();
    markers.retain(|marker| seen.insert(marker.clone()));
    let (rendered, included) = render_under(header, resolved, budget);
    let mut text = if rendered.starts_with(header) {
        rendered
    } else if rendered.is_empty() {
        header.to_owned()
    } else {
        format!("{header}\n{rendered}")
    };
    if !markers.is_empty() {
        text = format!("{text}\n{}", markers.join("\n"));
    }
    (Some(text), included)
}

fn user_startup_rules(source: &RulesSource, markers: &mut Vec<String>) -> Vec<ResolvedRule> {
    let Some(directory) = source.user_rules_dir.as_deref() else {
        return Vec::new();
    };
    let paths = match direct_markdown_files(directory) {
        Ok(paths) => paths,
        Err(error) => {
            disable(&error, markers);
            return Vec::new();
        }
    };
    paths
        .into_iter()
        .filter_map(|path| match resolve_user_rule(directory, &path) {
            Ok(Some(rule)) => Some(rule),
            Ok(None) => None,
            Err(error) => {
                disable(&error, markers);
                None
            }
        })
        .collect()
}

fn user_agents_rule(source: &RulesSource, markers: &mut Vec<String>) -> Option<ResolvedRule> {
    let path = source.user_agents_md.as_deref()?;
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(source) => {
            disable(
                &RulesError::Io {
                    path: path.to_path_buf(),
                    source,
                },
                markers,
            );
            return None;
        }
    }
    let directory = path.parent()?;
    match source_for_path(directory, path, RuleKind::AgentsMd, RuleScope::User, 0)
        .and_then(resolve_agents)
    {
        Ok(rule) => Some(rule),
        Err(error) => {
            disable(&error, markers);
            None
        }
    }
}

fn project_root_rules(root: &Path, markers: &mut Vec<String>) -> Vec<ResolvedRule> {
    project_root_sources(root, markers)
        .into_iter()
        .filter_map(|source| match resolve_agents(source) {
            Ok(rule) => Some(rule),
            Err(error) => {
                disable(&error, markers);
                None
            }
        })
        .collect()
}

/// The existing files of [`PROJECT_ROOT_RULE_FILES`], each checked to stay inside `root`.
fn project_root_sources(root: &Path, markers: &mut Vec<String>) -> Vec<RuleSourceFile> {
    PROJECT_ROOT_RULE_FILES
        .into_iter()
        .filter_map(|name| {
            let path = root.join(name);
            if !path.is_file() {
                return None;
            }
            match source_for_path(root, &path, RuleKind::AgentsMd, RuleScope::Project, 0) {
                Ok(source) => Some(source),
                Err(error) => {
                    disable(&error, markers);
                    None
                }
            }
        })
        .collect()
}

fn resolve_user_rule(directory: &Path, path: &Path) -> Result<Option<ResolvedRule>, RulesError> {
    let source = source_for_path(directory, path, RuleKind::ScopedRule, RuleScope::User, 0)?;
    let raw = read_text(&source.canonical_path)?;
    let meta = parse_frontmatter(&source.canonical_path, &raw)?;
    if !meta.always_apply {
        return Ok(None);
    }
    Ok(Some(ResolvedRule {
        source,
        meta,
        body: body_without_frontmatter(&raw).to_string(),
    }))
}

fn resolve_for_targets(
    source: RuleSourceFile,
    targets: &[String],
) -> Result<Option<ResolvedRule>, RulesError> {
    if source.kind == RuleKind::AgentsMd {
        return resolve_agents(source).map(Some);
    }
    let raw = read_text(&source.canonical_path)?;
    let meta = parse_frontmatter(&source.canonical_path, &raw)?;
    let mut selected = false;
    for target in targets {
        if matches(&meta, target).map_err(|error| match error {
            RulesError::InvalidGlob { .. } => RulesError::InvalidGlob {
                path: source.canonical_path.clone(),
            },
            other => other,
        })? {
            selected = true;
            break;
        }
    }
    Ok(selected.then(|| ResolvedRule {
        source,
        meta,
        body: body_without_frontmatter(&raw).to_string(),
    }))
}

fn resolve_agents(source: RuleSourceFile) -> Result<ResolvedRule, RulesError> {
    let body = read_text(&source.canonical_path)?;
    Ok(ResolvedRule {
        source,
        meta: RuleMeta {
            always_apply: true,
            globs: Vec::new(),
        },
        body,
    })
}

fn direct_markdown_files(directory: &Path) -> Result<Vec<PathBuf>, RulesError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(RulesError::Io {
                path: directory.to_path_buf(),
                source,
            });
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| RulesError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "md") && path.is_file() {
            paths.push(path);
        }
    }
    paths.sort_by(|left, right| left.file_name().cmp(&right.file_name()));
    Ok(paths)
}

fn source_for_path(
    root: &Path,
    path: &Path,
    kind: RuleKind,
    scope: RuleScope,
    depth: u32,
) -> Result<RuleSourceFile, RulesError> {
    let canonical_root = std::fs::canonicalize(root).map_err(|source| RulesError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let canonical_path = std::fs::canonicalize(path).map_err(|source| RulesError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !canonical_path.starts_with(&canonical_root) {
        return Err(RulesError::EscapedRoot {
            path: path.to_path_buf(),
        });
    }
    let relative = path
        .strip_prefix(root)
        .map_err(|_| RulesError::EscapedRoot {
            path: path.to_path_buf(),
        })?;
    Ok(RuleSourceFile {
        canonical_path,
        rel_path: relative.to_string_lossy().replace('\\', "/"),
        dir_kind: None,
        depth,
        kind,
        scope,
    })
}

fn read_text(path: &Path) -> Result<String, RulesError> {
    std::fs::read_to_string(path).map_err(|source| RulesError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn lexical_relative(root: &Path, target: &Path) -> Option<String> {
    let absolute = if target.is_absolute() {
        target.to_path_buf()
    } else {
        root.join(target)
    };
    absolute
        .strip_prefix(root)
        .ok()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
}

fn disable(error: &RulesError, markers: &mut Vec<String>) {
    tracing::warn!(error = %error, "project rule source disabled");
    markers.push(tools::escape_control_markers(&format!(
        "- [rules disabled: {error}]"
    )));
}
