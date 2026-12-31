//! Whether a GitHub intake is current, judged on a fresh read of the owner's file. It never
//! writes. The runtime asks while it holds the spawn intent and the admission lock, so this
//! takes no lock of the host or of the runtime: it reads the main file, the sidebar file, the
//! storage reader and the saved marker of a run.

#![cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]

use std::path::{Path, PathBuf};

use config::{Config, GithubBinding, GithubGeneration, GithubRead, LoadOptions};
use runtime::github_intake::{GithubClaim, GithubIntakeAuthority};
use runtime::{AgentRuntime, IntakeKind, RunId, WeakAgentRuntime};
use storage::thread_root_start::StartKind;
use workspace_state::SidebarStore;

use super::observe::written;
use crate::discord_binding::{StartRecords, canonical, intake_eligibility};

#[derive(Clone)]
pub(crate) struct Parts {
    /// The core's configuration directory.
    pub(crate) dir: PathBuf,
    pub(crate) sidebar: PathBuf,
    pub(crate) runtime: WeakAgentRuntime,
}

/// Which binding is asked for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Select<'a> {
    /// The one of this canonical project root.
    Root(&'a Path),
    /// The one whose intake thread this is.
    Thread(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CurrentGithub {
    pub(crate) key: String,
    /// Canonical.
    pub(crate) root: PathBuf,
    pub(crate) thread: String,
    pub(crate) generation: GithubGeneration,
}

/// The current intake `select` names: an enabled, usable binding that is the only one of its
/// project, that no Discord binding collides with, whose stored identity is the file's and
/// whose thread is a dedicated intake. `None` for anything that cannot be read.
pub(crate) fn current(parts: &Parts, select: Select<'_>) -> Option<CurrentGithub> {
    // `[github]` and the Discord settings are judged on one and the same text.
    let text = config::read_main_text(&parts.dir).ok()?;
    let GithubRead::Observed(settings) = config::parse_github_text(&text) else {
        return None;
    };
    let loaded = Config::load_strict_with_file_text(
        &LoadOptions {
            user_config_dir: Some(parts.dir.clone()),
            read_env: false,
            ..Default::default()
        },
        &parts.dir.join("config.toml"),
        &text,
    )
    .ok()?;
    let candidates: Vec<(&str, &GithubBinding, &str, PathBuf)> = settings
        .bindings
        .iter()
        .filter(|(_, binding)| binding.enabled)
        .filter_map(|(key, binding)| {
            let thread = binding.intake_thread.as_deref()?;
            let root = canonical(&binding.project_root)?;
            Some((key.as_str(), binding, thread, root))
        })
        .collect();
    let (key, binding, thread, root) =
        candidates
            .iter()
            .find(|(_, _, thread, root)| match select {
                Select::Root(wanted) => root == wanted,
                Select::Thread(wanted) => *thread == wanted,
            })?;
    // Two bindings of one project cannot be told apart by it: neither is current.
    if candidates.iter().filter(|other| other.3 == *root).count() > 1
        || collides_with_discord(&loaded, binding)
    {
        return None;
    }
    let runtime = parts.runtime.upgrade()?;
    let row = runtime
        .with_storage_reader(|db| db.github_binding_row(key))
        .ok()??;
    let row = row?;
    if row.removed
        || row.project_root != written(&binding.project_root)
        || row.intake_thread.as_deref() != Some(*thread)
        || !eligible(parts, &runtime, root, thread)
    {
        return None;
    }
    Some(CurrentGithub {
        key: (*key).to_owned(),
        root: root.clone(),
        thread: (*thread).to_owned(),
        generation: GithubGeneration::from_u64(row.generation),
    })
}

/// Whether a Discord binding, enabled or not and in either format, takes the binding's intake
/// or conversation thread as its intake.
fn collides_with_discord(loaded: &Config, binding: &GithubBinding) -> bool {
    let named = |thread: &str| {
        [&binding.intake_thread, &binding.conversation_thread]
            .into_iter()
            .any(|ours| ours.as_deref() == Some(thread))
    };
    loaded
        .discord
        .bindings
        .values()
        .any(|discord| named(&discord.intake_thread))
        || loaded
            .discord_closed
            .iter()
            .filter_map(|discord| discord.intake_thread.as_deref())
            .any(named)
}

/// Discord's thread rules for an intake, asked for a GitHub one. That check accepts a history
/// that is all `DiscordIntake`, so here a GitHub intake run answers that and every other run
/// answers ordinary. The answers mean nothing outside this call.
fn eligible(parts: &Parts, runtime: &AgentRuntime, root: &Path, thread: &str) -> bool {
    let Ok(document) = SidebarStore::new(parts.sidebar.clone()).read_unlocked() else {
        return false;
    };
    let Some(project) = document
        .sidebar
        .projects
        .iter()
        .find(|project| canonical(&project.repo_root).is_some_and(|found| found == root))
    else {
        return false;
    };
    intake_eligibility(
        thread,
        project,
        root,
        &document.sidebar.threads,
        |thread| {
            runtime
                .with_storage_reader(|db| db.thread(thread))
                .ok()
                .flatten()
                .flatten()
        },
        |run| {
            accepted(run.parse::<RunId>().is_ok_and(|run| {
                matches!(
                    runtime.saved_intake_marker_kind(run),
                    Ok(Some(IntakeKind::Github))
                )
            }))
        },
        |thread| started(runtime, thread),
    )
    .is_ok()
}

fn accepted(github_intake: bool) -> StartKind {
    if github_intake {
        StartKind::DiscordIntake
    } else {
        StartKind::Ordinary
    }
}

/// `None` when the start records cannot be read.
fn started(runtime: &AgentRuntime, thread: &str) -> Option<StartRecords> {
    let starts = runtime
        .with_storage_reader(|db| db.thread_root_starts(thread))
        .ok()?;
    Some(
        starts
            .unwrap_or_default()
            .into_iter()
            .map(|start| {
                let kind = accepted(start.kind() == StartKind::GithubIntake);
                (start.run_id, kind)
            })
            .collect(),
    )
}

/// The runtime's authority question, answered from a fresh judgement each time.
pub(crate) struct GithubAuthority(pub(crate) Parts);

impl GithubIntakeAuthority for GithubAuthority {
    fn is_current(&self, claim: GithubClaim<'_>) -> bool {
        canonical(claim.project_root)
            .and_then(|root| current(&self.0, Select::Root(&root)))
            .is_some_and(|found| {
                found.thread == claim.thread && found.generation == claim.generation
            })
    }
}
