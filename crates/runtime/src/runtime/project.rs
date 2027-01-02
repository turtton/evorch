//! Per-run project binding: every run works in the project it was started in.
//!
//! A root run takes its project from [`RunConfig::project_root`] or, when the
//! host leaves it unset, from the project active at registration. Children
//! always inherit their parent's project, so switching the active project never
//! moves work that is already in flight.

use super::*;
use crate::rules::ProjectTrust;

/// Composes the model a project's runs use; `None` keeps the runtime model.
pub type ProjectModelResolver =
    Arc<dyn Fn(&std::path::Path) -> Option<Arc<dyn AgentModel>> + Send + Sync>;

/// What the host's project models already hold for a root, without composing anything:
/// `None` when the project's model has not been composed yet, `Some(None)` when the project
/// uses the runtime's own model, `Some(Some(model))` for the composed one.
pub type ProjectModelPeek =
    Arc<dyn Fn(&std::path::Path) -> Option<Option<Arc<dyn AgentModel>>> + Send + Sync>;

/// Names a project root for project-partitioned records such as learned memory.
pub type ProjectSlugResolver = Arc<dyn Fn(&std::path::Path) -> String + Send + Sync>;

/// What the host declared about one project root, with the write flag its runs
/// hold. One lock keeps the two in step.
#[derive(Debug, Default)]
pub(crate) struct ProjectTrustEntry {
    /// `None` while only a run has asked for the flag.
    pub(crate) declared: Option<ProjectTrust>,
    /// On while the project is unapproved: runs mount it read-only.
    pub(crate) read_only: sandbox::LiveFlag,
}

/// Project-scoped inputs resolved once per project root and shared by its runs.
pub(crate) struct ProjectContext {
    /// The canonical root, so every spelling of a project mounts and reads the same path.
    pub(crate) root: PathBuf,
    pub(crate) rules: Option<Arc<RulesSource>>,
    pub(crate) model: Arc<dyn AgentModel>,
    /// Whether `<root>/.agents/evorch/skills` may reach this project's runs.
    pub(crate) repo_skills: bool,
    slug: OnceLock<String>,
}

impl Shared {
    /// The project new root runs bind to when the host does not name one.
    pub(crate) fn active_project_root(&self) -> Option<PathBuf> {
        self.active_project_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn project(&self, root: &std::path::Path) -> Arc<ProjectContext> {
        let root = canonical_root(root);
        let mut projects = self
            .projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(project) = projects.get(&root) {
            return Arc::clone(project);
        }
        let model = self
            .project_models
            .get()
            .and_then(|resolve| resolve(&root))
            .unwrap_or_else(|| Arc::clone(&self.model));
        let project = self.build_project(&root, model);
        projects.insert(root, Arc::clone(&project));
        project
    }

    fn build_project(
        &self,
        root: &std::path::Path,
        model: Arc<dyn AgentModel>,
    ) -> Arc<ProjectContext> {
        let declared = self.declared_trust(root);
        Arc::new(ProjectContext {
            root: root.to_path_buf(),
            rules: self.rules().map(|rules| {
                let rules = rules.with_project_root(Some(root.to_path_buf()));
                Arc::new(match declared {
                    Some(trust) => rules.with_trust(trust),
                    None => rules,
                })
            }),
            model,
            repo_skills: ProjectTrust::admits_repo_skills(declared),
            slug: OnceLock::new(),
        })
    }

    /// The project at `root` as it is already known, for a read that must not start anything:
    /// the model the project's runs use if it was composed (or is the runtime's own), and
    /// `None` when asking for it would compose it, which builds providers and reads
    /// credentials. Nothing is remembered.
    pub(crate) fn project_if_resolved(
        &self,
        root: &std::path::Path,
    ) -> Option<Arc<ProjectContext>> {
        let root = canonical_root(root);
        if let Some(project) = self
            .projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&root)
        {
            return Some(Arc::clone(project));
        }
        let model = match (self.project_models.get(), self.project_model_peek.get()) {
            (None, _) => Arc::clone(&self.model),
            (Some(_), Some(peek)) => peek(&root)?.unwrap_or_else(|| Arc::clone(&self.model)),
            (Some(_), None) => return None,
        };
        Some(self.build_project(&root, model))
    }

    /// Where the skills of a message in `root` are found: the canonical root and whether the
    /// project's own skills are trusted. Needs no model, so no project is composed.
    pub(crate) fn skill_scope(&self, root: &std::path::Path) -> (PathBuf, bool) {
        let root = canonical_root(root);
        let repo_skills = ProjectTrust::admits_repo_skills(self.declared_trust(&root));
        (root, repo_skills)
    }

    pub(crate) fn declared_trust(&self, root: &std::path::Path) -> Option<ProjectTrust> {
        self.project_trust
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&canonical_root(root))
            .and_then(|entry| entry.declared)
    }

    /// The write flag of the runs started in `root`: that of its own
    /// declaration, else of the nearest declared ancestor (a run started below a
    /// project's root), else the still-off flag of `root` itself.
    pub(crate) fn project_read_only(&self, root: &std::path::Path) -> sandbox::LiveFlag {
        let root = canonical_root(root);
        let mut entries = self
            .project_trust
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let declared = root.ancestors().find_map(|ancestor| {
            entries
                .get(ancestor)
                .filter(|entry| entry.declared.is_some())
                .map(|entry| entry.read_only.clone())
        });
        declared.unwrap_or_else(|| entries.entry(root).or_default().read_only.clone())
    }

    /// The live allowed-directory list of a project. Created empty on first use,
    /// so a run started before the host declares anything still sees later changes.
    pub(crate) fn project_allowed_directories(&self, root: &std::path::Path) -> sandbox::LivePaths {
        self.allowed_directories
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(canonical_root(root))
            .or_default()
            .clone()
    }

    pub(crate) fn run_project(&self, config: &RunConfig) -> Option<Arc<ProjectContext>> {
        config
            .project_root
            .as_deref()
            .map(|root| self.project(root))
    }

    /// The project of a registered run, if it is bound to one.
    pub(crate) fn project_of(&self, run: RunId) -> Option<Arc<ProjectContext>> {
        let root = lock_runs(&self.runs)
            .get(&run)
            .and_then(|entry| entry.config.project_root.clone())?;
        Some(self.project(&root))
    }

    /// The record partition of a run's project, when the host names projects.
    pub(crate) fn project_slug(&self, root: &std::path::Path) -> Option<String> {
        let resolve = self.project_slugs.get()?;
        let project = self.project(root);
        Some(project.slug.get_or_init(|| resolve(&project.root)).clone())
    }

    /// The model that serves `config`'s project.
    pub(crate) fn model_for(&self, config: &RunConfig) -> Arc<dyn AgentModel> {
        self.run_project(config).map_or_else(
            || Arc::clone(&self.model),
            |project| Arc::clone(&project.model),
        )
    }

    pub(crate) fn validate_setup_project(
        &self,
        parent: Option<RunId>,
        role: Role,
        config: &RunConfig,
    ) -> Result<(), RuntimeError> {
        let reserved = self.setup.get().map(|(root, _)| root);
        let in_reserved =
            config
                .project_root
                .as_ref()
                .zip(reserved)
                .is_some_and(|(requested, reserved)| {
                    requested == reserved || canonical_root(requested) == *reserved
                });
        let setup = config.purpose.setup_binding().is_some();
        if setup == in_reserved
            && (!setup
                || (config.project_root.as_ref() == reserved
                    && reserved
                        .is_some_and(|root| root.canonicalize().is_ok_and(|path| path == *root))
                    && crate::setup::valid_config(config, role, parent)))
        {
            return Ok(());
        }
        Err(RuntimeError::Model {
            reason: crate::setup::START_AGAIN.into(),
        })
    }

    /// Children inherit their parent's project; roots fall back to the active one.
    pub(crate) fn bind_project(&self, parent: Option<RunId>, config: &mut RunConfig) {
        if let Some(parent) = parent
            && let Some(root) = lock_runs(&self.runs)
                .get(&parent)
                .and_then(|entry| entry.config.project_root.clone())
        {
            config.project_root = Some(root);
        }
        if config.project_root.is_none() {
            config.project_root = self.active_project_root();
        }
    }
}

impl AgentRuntime {
    /// One applied model snapshot for a project's picker metadata and validation.
    pub fn project_model_snapshot(&self, root: &std::path::Path) -> Arc<dyn AgentModel> {
        let model = self.shared.project(root).model.clone();
        model.invocation_snapshot().unwrap_or(model)
    }

    /// Lets the host compose each project's model, for example from its
    /// selected role profile. Set once before starting runs; first wins.
    #[must_use]
    pub fn with_project_models(self, resolver: ProjectModelResolver) -> Self {
        let _ = self.shared.project_models.set(resolver);
        self
    }

    /// Lets a read ask which project models the host already composed, without composing one.
    /// Without it a read-only preview of a project with host-composed models reports that the
    /// model is not resolved. Set once; first wins.
    #[must_use]
    pub fn with_project_model_peek(self, peek: ProjectModelPeek) -> Self {
        let _ = self.shared.project_model_peek.set(peek);
        self
    }

    /// Whether the models of the project at `root` (the active project when `None`) are already
    /// composed, so a read-only preview can name its model without composing it.
    #[must_use]
    pub fn project_model_resolved(&self, root: Option<&std::path::Path>) -> bool {
        root.map(std::path::Path::to_path_buf)
            .or_else(|| self.shared.active_project_root())
            .is_none_or(|root| self.shared.project_if_resolved(&root).is_some())
    }

    /// Makes the runs `root` starts from now on ask the host's resolver for the project's
    /// model again, after the host changed what it answers (a project selected another role
    /// configuration). A run that is working keeps the model its loop took when it started:
    /// its next request is a continuation of what it already sent. Nothing else of the
    /// project (rules, trust, allowed directories) is touched.
    pub fn refresh_project_model(&self, root: &std::path::Path) {
        self.shared
            .projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&canonical_root(root));
    }

    /// Declares whether the host trusts a project. Its own instructions
    /// (`AGENTS.md` rules and `.agents/evorch/skills`) reach only runs started
    /// after an approval. Write access is live: while the project is unapproved,
    /// running runs see its root read-only from their next command or file tool
    /// call (a command already running keeps the mounts it started with).
    pub fn set_project_trust(&self, root: PathBuf, trust: ProjectTrust) {
        let root = canonical_root(&root);
        let trust = if self.setup_workspace() == Some(root.as_path()) {
            ProjectTrust::Unapproved
        } else {
            trust
        };
        {
            let mut entries = self
                .shared
                .project_trust
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = entries.entry(root.clone()).or_default();
            entry.declared = Some(trust);
            entry.read_only.set(trust == ProjectTrust::Unapproved);
        }
        // Rebuilt on next use; running runs keep the context they started with.
        self.shared
            .projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&root);
    }

    /// The live write flag of the runs started in `root`: on while the project
    /// that governs `root` is declared unapproved.
    pub fn project_read_only(&self, root: &std::path::Path) -> sandbox::LiveFlag {
        self.shared.project_read_only(root)
    }

    /// Declares the trusted allowed directories of a project (ADR 0032). Running
    /// runs see the new list from their next command or file tool call; a
    /// background shell job keeps the mounts it started with. Missing paths are
    /// skipped so they never block a run.
    pub fn set_project_allowed_directories(&self, root: PathBuf, directories: Vec<PathBuf>) {
        if self
            .setup_workspace()
            .is_some_and(|reserved| canonical_root(&root) == reserved)
        {
            return;
        }
        let mut paths = Vec::with_capacity(directories.len());
        for directory in directories {
            match directory.canonicalize() {
                Ok(path) if path.is_dir() => {
                    if !paths.contains(&path) {
                        paths.push(path);
                    }
                }
                Ok(_) => {
                    tracing::warn!(directory = %directory.display(), "allowed directory is not a directory; skipped");
                }
                Err(error) => {
                    tracing::warn!(%error, directory = %directory.display(), "allowed directory is unavailable; skipped");
                }
            }
        }
        self.shared.project_allowed_directories(&root).set(paths);
    }

    /// The live list of a project's declared, existing allowed directories, the same
    /// handle its runs mount. It exists whether or not runs are sandboxed.
    pub fn project_allowed_directories(&self, root: &std::path::Path) -> sandbox::LivePaths {
        self.shared.project_allowed_directories(root)
    }

    /// Lets the host name each project for project-partitioned records, so a
    /// run's learned memory lands in the project it worked in. First wins.
    #[must_use]
    pub fn with_project_slugs(self, resolver: ProjectSlugResolver) -> Self {
        let _ = self.shared.project_slugs.set(resolver);
        self
    }

    /// Registers the git processes of the runtime's own reads in the core's
    /// ledger. Set it before the first thread starts; first wins.
    #[must_use]
    pub fn with_spawn_ledger(self, ledger: sandbox::SpawnLedger) -> Self {
        let _ = self.shared.spawn_ledger.set(ledger);
        self
    }

    /// Resource owner for host-side git/slug reads. Never creates a second ledger.
    pub fn spawn_ledger(&self) -> Option<sandbox::SpawnLedger> {
        self.shared.spawn_ledger.get().cloned()
    }

    /// The name a run in `root` files its learned memory under, so the host
    /// reads lessons back from the same partition; `None` without a resolver.
    pub fn project_slug(&self, root: &std::path::Path) -> Option<String> {
        self.shared.project_slug(root)
    }
}

/// Project-keyed state (trust, contexts, allowed directories) is keyed by the
/// canonical root so a host and a run naming the same project differently agree.
fn canonical_root(root: &std::path::Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}
