//! Host-owned setup binding. No project, path or authority comes from the wire.
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use runtime::{
    AgentRuntime, RunConfig, RunPurpose,
    setup::{SetupCaller, SetupOverride, SetupProposalRejected, SetupProposalSink},
};
use workbench_protocol::{
    errors::{ErrorCode, RetryAdvice, WorkbenchError},
    ids::ProjectId,
};
use workspace_state::{SetupThreadBinding, SidebarStore};

pub(crate) mod guide;

pub(crate) use workbench_protocol::conversation::SETUP_PROJECT_ID as PROJECT;
pub(crate) const TITLE: &str = "Settings assistant";
pub(crate) const START: &str = "Help me set up initial model routing.";

pub(crate) fn project() -> ProjectId {
    ProjectId::new(PROJECT).expect("reserved project id")
}

pub(crate) fn unavailable() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::Conflict,
        "Setup authority is unavailable. Start a new Settings assistant conversation from Model Settings.",
        RetryAdvice::UserActionRequired,
    )
}

pub(crate) fn workspace_path_unavailable() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::Conflict,
        "The reserved setup workspace path has changed or is unavailable. \
         To use the existing setup, stop the core, \
         switch back to the original OS account (same UID), restore the configuration directory to \
         its original path, and restore XDG_RUNTIME_DIR to its original value (or unset it if it \
         was unset). Restart the core with the original --config-dir and open Model Settings. \
         If you cannot restore that environment, use your current account's private \
         XDG_RUNTIME_DIR (or unset it if your session does not provide one) and choose a new, empty \
         configuration directory owned by your current account. From outside the old setup workspace, run \
         `evorch-core --config-dir /path/to/new-empty-dir` and \
         `evorch-gui --config-dir /path/to/new-empty-dir` using the new path. Configure a provider \
         in Model Settings, restart the new core if prompted, and start a new Settings assistant conversation. \
         Do not copy evorch-events.db, sidebar.json, or the old setup workspace, and do not \
         register the old setup workspace as a project: old setup history is bound to its original \
         workspace and must stay separate.",
        RetryAdvice::UserActionRequired,
    )
}

pub(crate) fn denied() -> WorkbenchError {
    WorkbenchError::new(
        ErrorCode::PermissionDenied,
        "This operation is not available in the setup workspace.",
        RetryAdvice::Never,
    )
}

pub(crate) fn workspace(runtime: &AgentRuntime) -> Result<PathBuf, WorkbenchError> {
    let path = runtime.setup_workspace().ok_or_else(unavailable)?;
    core_instance::prepare_support_workspace(path).map_err(|_| unavailable())?;
    Ok(path.to_path_buf())
}

pub(crate) fn binding(
    sidebar: &Path,
    thread: &str,
) -> Result<Option<SetupThreadBinding>, WorkbenchError> {
    let doc = SidebarStore::new(sidebar)
        .read_unlocked()
        .map_err(|_| unavailable())?;
    let Some(record) = doc
        .sidebar
        .threads
        .iter()
        .find(|t| t.id == workspace_state::ThreadId::new(thread))
    else {
        return Ok(None);
    };
    if record.project_id == workspace_state::ProjectId::new(PROJECT) {
        return record.setup.clone().map(Some).ok_or_else(unavailable);
    }
    if record.setup.is_some() {
        return Err(unavailable());
    }
    Ok(None)
}

pub(crate) fn check_project(sidebar: &Path, root: &Path) -> Result<(), WorkbenchError> {
    let doc = SidebarStore::new(sidebar)
        .read_unlocked()
        .map_err(|_| unavailable())?;
    for project in &doc.sidebar.projects {
        if project.id == workspace_state::ProjectId::new(PROJECT) {
            if project.trust != workspace_state::TrustState::Unapproved
                || !project.allowed_directories.is_empty()
                || doc
                    .sidebar
                    .threads
                    .iter()
                    .any(|t| t.project_id == project.id && t.setup.is_none())
            {
                return Err(unavailable());
            }
            if project.repo_root != root {
                return Err(workspace_path_unavailable());
            }
        } else if project.repo_root == root
            || project.repo_root.canonicalize().is_ok_and(|p| p == root)
        {
            return Err(unavailable());
        }
    }
    Ok(())
}

pub(crate) fn config_dir_load(config_dir: &Path) -> Result<config::Config, WorkbenchError> {
    config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(config_dir.to_path_buf()),
        read_env: false,
        ..Default::default()
    })
    .map_err(|_| unavailable())
}

pub(crate) fn selection(config: &config::Config, provider: &str, model: &str) -> bool {
    config
        .providers
        .get(provider)
        .is_some_and(|p| crate::areas::settings::initial_routing::enabled_chat(p, model))
}

fn public_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.split('/')
            .all(|piece| !piece.is_empty() && piece != "." && piece != "..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_./-:+".contains(&b))
        && !s.contains(":/")
        && secret_guard::SecretRedactor::from_env().redact(s).text == s
}

pub(crate) fn run_config(
    runtime: &AgentRuntime,
    sidebar: &Path,
    config: &config::Config,
    bound: &SetupThreadBinding,
) -> Result<RunConfig, WorkbenchError> {
    let root = workspace(runtime)?;
    check_project(sidebar, &root)?;
    if !selection(config, &bound.provider, &bound.model)
        || !public_name(&bound.provider)
        || !public_name(&bound.model)
    {
        return Err(unavailable());
    }
    Ok(RunConfig {
        purpose: RunPurpose::Setup {
            binding: bound.binding.parse().map_err(|_| unavailable())?,
        },
        project_root: Some(root),
        model_preference: Some(runtime::ModelPreference {
            profile: bound.provider.clone(),
            model: Some(bound.model.clone()),
            reasoning_effort: None,
            daybreak: Default::default(),
            speed: Default::default(),
        }),
        conversation: true,
        interactive: true,
        keep_alive: true,
        ..Default::default()
    })
}

pub(crate) fn summary(config: &config::Config, selected: &SetupThreadBinding) -> String {
    use config::binding_change::INITIAL_ROLES;
    use serde_json::json;
    let choices: Vec<_> = config
        .providers
        .iter()
        .filter(|(name, _)| public_name(name))
        .flat_map(|(name, provider)| {
            provider
                .enabled_model_ids()
                .into_iter()
                .filter(|id| public_name(id) && provider.model_kind(id) == config::ModelKind::Chat)
                .map(move |id| json!({"provider": name, "model": id}))
        })
        .take(32)
        .collect();
    let roles: Vec<_> = INITIAL_ROLES.iter().map(|role| json!({"role": role, "configured": config.routing.routes.contains_key(*role) || config.agents.binding_for(role, None).is_ok_and(|b| b.head_route() != *role)})).collect();
    json!({"selected": {"provider": selected.provider, "model": selected.model}, "choices": choices, "roles": roles}).to_string()
}

struct Proposals {
    sidebar: PathBuf,
    settings: crate::areas::settings::WeakSettingsArea,
    source: crate::projection::ProjectionSource,
    runtime: runtime::WeakAgentRuntime,
}

impl SetupProposalSink for Proposals {
    fn prepare(
        &self,
        caller: SetupCaller<'_>,
        overrides: Vec<SetupOverride>,
    ) -> Result<(), SetupProposalRejected> {
        let runtime = self.runtime.upgrade().ok_or(SetupProposalRejected)?;
        let root = workspace(&runtime).map_err(|_| SetupProposalRejected)?;
        let bound = binding(&self.sidebar, caller.thread)
            .map_err(|_| SetupProposalRejected)?
            .ok_or(SetupProposalRejected)?;
        if caller.root != root
            || bound.binding != caller.binding.to_string()
            || !matches!(runtime.with_storage_reader(|db| db.thread(caller.thread)), Ok(Some(Some(row)))
                if row.root_run_id.as_deref() == Some(caller.run.to_string().as_str()) && row.project_root.as_deref().map(Path::new) == Some(root.as_path()))
        {
            return Err(SetupProposalRejected);
        }
        self.settings
            .upgrade()
            .ok_or(SetupProposalRejected)?
            .submit_setup_proposal(
                self.source.clone(),
                workbench_protocol::ids::ThreadId::new(caller.thread)
                    .map_err(|_| SetupProposalRejected)?,
                bound.provider,
                bound.model,
                overrides
                    .into_iter()
                    .map(|item| (item.role, (item.provider, item.model)))
                    .collect(),
            )
            .map_err(|_| SetupProposalRejected)
    }
}

pub(crate) fn install(
    runtime: &AgentRuntime,
    config_dir: &Path,
    settings: crate::areas::settings::SettingsArea,
    projection: &Arc<crate::projection::Projection>,
    guide: Arc<dyn runtime::setup::SetupGuideSource>,
) {
    let root = core_instance::ConfigIdentity::new(config_dir)
        .and_then(|identity| identity.support_workspace_path());
    if let (Ok(root), Some(settings), Ok(source)) = (
        root,
        settings.downgrade(),
        projection.source("conversation"),
    ) {
        let sidebar = config_dir.join("sidebar.json");
        runtime.declare_setup(
            root,
            Arc::new(Proposals {
                sidebar,
                settings,
                source,
                runtime: runtime.downgrade(),
            }),
            guide,
        );
    }
}
