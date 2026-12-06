//! Non-startup projects select their own role profile, but share credentials,
//! the bus and the user configuration. Runtime caches each project's context.
use super::BootstrapOptions;
use std::sync::Arc;

/// The model and recovery paths must select the same on-disk catalog. Resolve
/// XDG once per resolver; an absent run project uses the startup model.
#[derive(Clone)]
pub(super) struct ModelCatalogResolver {
    startup_project: std::path::PathBuf,
    startup_directory: std::path::PathBuf,
    other_directory: std::path::PathBuf,
}
impl ModelCatalogResolver {
    pub(super) fn new(options: &super::BootstrapOptions) -> Self {
        Self {
            startup_project: options.project_root.clone(),
            startup_directory: catalog::default_cache_dir(),
            other_directory: options.config_dir.join("catalog"),
        }
    }
    pub(super) fn for_project(&self, root: Option<&std::path::Path>) -> std::path::PathBuf {
        if root.is_none_or(|root| root == self.startup_project) {
            self.startup_directory.clone()
        } else {
            self.other_directory.clone()
        }
    }
}

/// The models of the project at the path: from its files, or (`Some`) from them with the given
/// text read as the project's own `config.toml`, which is not written yet.
type Compose = Arc<
    dyn Fn(&std::path::Path, Option<&str>) -> Result<Arc<dyn runtime::AgentModel>, String>
        + Send
        + Sync,
>;

#[derive(Default)]
struct Registry {
    /// What the runs a project starts from now on use. The startup project has no entry until
    /// it selects a role configuration of its own: the runtime's model serves it until then.
    current: std::collections::BTreeMap<std::path::PathBuf, Arc<runtime::compose::SwitchableModel>>,
    /// Every model composed for a project, including the ones a later selection replaced for
    /// new runs: a run that started with one of them keeps it until its loop ends, and an
    /// explicit Reload Models must still reach it. Held weakly, so a model nobody uses goes.
    generations: Vec<(
        std::path::PathBuf,
        std::sync::Weak<runtime::compose::SwitchableModel>,
    )>,
}

/// The models of the projects other than the startup one, and of the startup project once it
/// selects its own role configuration. Cloning shares the registry.
#[derive(Clone)]
pub(super) struct ProjectModelRegistry {
    startup_project: std::path::PathBuf,
    compose: Compose,
    registry: Arc<std::sync::Mutex<Registry>>,
    options: BootstrapOptions,
    credentials: Arc<dyn sandbox::CredentialStore>,
    bus: Arc<event_bus::EventBus>,
    capacity: runtime::ProviderCapacity,
}

impl ProjectModelRegistry {
    pub(super) fn new(
        options: &BootstrapOptions,
        credentials: Arc<dyn sandbox::CredentialStore>,
        bus: Arc<event_bus::EventBus>,
        capacity: runtime::ProviderCapacity,
    ) -> Self {
        let options = options.clone();
        let compose_options = options.clone();
        let compose_credentials = credentials.clone();
        let compose_bus = bus.clone();
        let compose_capacity = capacity.clone();
        let compose: Compose = Arc::new(move |root, candidate| {
            let load_options = config::LoadOptions {
                project_dir: Some(root.to_path_buf()),
                user_config_dir: Some(compose_options.config_dir.clone()),
                read_env: false,
                ..Default::default()
            };
            let config = match candidate {
                Some(text) => config::Config::load_strict_with_file_text(
                    &load_options,
                    &config::project_main_config_path(root),
                    text,
                ),
                None => config::Config::load_strict(&load_options),
            }
            .map_err(|e| e.to_string())?;
            super::models::compose_production_model_shared(
                &config,
                &super::models::ProductionModel {
                    credential_store: compose_credentials.clone(),
                    bus: compose_bus.clone(),
                    env: Arc::new(routing::ProcessEnv),
                    model_catalog_dir: Some(
                        ModelCatalogResolver::new(&compose_options).for_project(Some(root)),
                    ),
                    load_options,
                },
                compose_capacity.clone(),
            )
            .map(|model| model as Arc<dyn runtime::AgentModel>)
            .map_err(|e| e.to_string())
        });
        Self {
            startup_project: options.project_root.clone(),
            compose,
            registry: Arc::default(),
            options,
            credentials,
            bus,
            capacity,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn publish(
        &self,
        registry: &mut Registry,
        root: &std::path::Path,
        model: Arc<dyn runtime::AgentModel>,
    ) -> Arc<runtime::compose::SwitchableModel> {
        let model = Arc::new(runtime::compose::SwitchableModel::new(model));
        registry.current.insert(root.to_path_buf(), model.clone());
        registry
            .generations
            .retain(|(_, generation)| generation.strong_count() > 0);
        registry
            .generations
            .push((root.to_path_buf(), Arc::downgrade(&model)));
        model
    }

    /// The models of the runtime's projects; the startup project is the runtime's own until
    /// [`Self::select`] gives it one.
    pub(super) fn resolver(&self) -> runtime::ProjectModelResolver {
        let this = self.clone();
        Arc::new(move |root| {
            let mut registry = this.lock();
            if let Some(model) = registry.current.get(root) {
                return Some(model.clone() as Arc<dyn runtime::AgentModel>);
            }
            if root == this.startup_project {
                return None;
            }
            let composed = (this.compose)(root, None).unwrap_or_else(|error| {
                tracing::warn!(%error, "project model unavailable");
                Arc::new(runtime::compose::UnconfiguredModel)
            });
            Some(this.publish(&mut registry, root, composed) as Arc<dyn runtime::AgentModel>)
        })
    }

    /// What [`Self::resolver`] would answer for a root that is composed already, or the
    /// runtime's own for the startup project; `None` for one it would compose now. Composes
    /// nothing.
    pub(super) fn peek(&self) -> runtime::ProjectModelPeek {
        let this = self.clone();
        Arc::new(move |root| {
            if let Some(model) = this.lock().current.get(root) {
                return Some(Some(model.clone() as Arc<dyn runtime::AgentModel>));
            }
            let startup = &this.startup_project;
            (root == startup || startup.canonicalize().is_ok_and(|path| path == root))
                .then_some(None)
        })
    }

    /// The project at `root` is about to select another role configuration, which makes its
    /// `config.toml` hold `candidate`: compose its models from that text now, changing nothing,
    /// and return what hands them to the runs the project starts from now on. A run that is
    /// working keeps its own model, so its next request still extends what it sent. Nothing
    /// is replaced inside an existing model, and no other project is touched.
    ///
    /// # Errors
    /// The project's configuration does not load or compose; nothing changed.
    pub(super) fn prepare(
        &self,
        root: &std::path::Path,
        candidate: &str,
        runtime: runtime::AgentRuntime,
    ) -> Result<crate::areas::ProjectModelsPublish, String> {
        let root = root.to_path_buf();
        let composed = (self.compose)(&root, Some(candidate))?;
        let this = self.clone();
        Ok(Box::new(move || {
            this.publish(&mut this.lock(), &root, composed);
            runtime.refresh_project_model(&root);
        }))
    }

    /// Explicit Reload Models: every model composed for a project that something still uses,
    /// the ones new runs use and the ones older runs keep, takes the configuration its
    /// project's files hold now, from the next request on.
    pub(super) fn reload(&self) -> Result<(), String> {
        let live: Vec<_> = {
            let mut registry = self.lock();
            registry
                .generations
                .retain(|(_, generation)| generation.strong_count() > 0);
            registry
                .generations
                .iter()
                .filter_map(|(root, generation)| Some((root.clone(), generation.upgrade()?)))
                .collect()
        };
        for (root, model) in live {
            let model_catalog_dir =
                Some(ModelCatalogResolver::new(&self.options).for_project(Some(&root)));
            let load_options = config::LoadOptions {
                project_dir: Some(root),
                user_config_dir: Some(self.options.config_dir.clone()),
                read_env: false,
                ..Default::default()
            };
            let config = config::Config::load_strict(&load_options).map_err(|e| e.to_string())?;
            let context = super::models::ProductionModel {
                load_options,
                credential_store: self.credentials.clone(),
                bus: self.bus.clone(),
                env: Arc::new(routing::ProcessEnv),
                model_catalog_dir,
            };
            model.replace(
                super::models::compose_production_model_shared(
                    &config,
                    &context,
                    self.capacity.clone(),
                )
                .map_err(|e| e.to_string())?,
            );
        }
        Ok(())
    }
}
