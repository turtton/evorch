//! GUI-independent provider construction and live project model reloads.
use std::sync::Arc;

use runtime::AgentModel as _;

use runtime::compose::{
    CompositionError, ProviderCapacity, RoutedModel, compose_routed_model_shared,
};

#[derive(Clone)]
pub struct ProductionModel {
    pub load_options: config::LoadOptions,
    pub credential_store: Arc<dyn sandbox::CredentialStore>,
    pub bus: Arc<event_bus::EventBus>,
    pub env: Arc<dyn routing::EnvLookup>,
    /// models.dev cache directory; `None` uses [`catalog::default_cache_dir`].
    pub model_catalog_dir: Option<std::path::PathBuf>,
}

/// Composes a model with request counts of its own, holding the limits `config` declares.
/// The core composes with [`compose_production_model_shared`] so that every model counts in
/// one registry.
pub fn compose_production_model(
    config: &config::Config,
    context: &ProductionModel,
) -> Result<Arc<RoutedModel>, CompositionError> {
    compose_production_model_shared(config, context, ProviderCapacity::from_config(config))
}

/// [`compose_production_model`] counting requests in `capacity`, shared with the core's other
/// models. The limits in `config` are not applied to it: the owner of the registry applies
/// them when the core starts and when a reload has succeeded.
pub fn compose_production_model_shared(
    config: &config::Config,
    context: &ProductionModel,
    capacity: ProviderCapacity,
) -> Result<Arc<RoutedModel>, CompositionError> {
    let user_dir = context
        .load_options
        .user_config_dir
        .clone()
        .or_else(config::user_config_dir);
    if user_dir.is_none()
        && config.providers.values().any(|profile| {
            profile.provider_type == config::ProviderTypeConfig::AnthropicSubscription
        })
    {
        return Err(routing::RoutingError::InvalidProfile {
            reason: "Claude installation identity requires a user configuration directory".into(),
        }
        .into());
    }
    compose_routed_model_shared(
        config,
        routing::ComposeDeps {
            credential_store: context.credential_store.clone(),
            event_bus: Some(context.bus.clone()),
            env: context.env.clone(),
            catalog: model::ModelCatalog::new(),
            factory: routing::factory::FactoryOptions {
                codex_lock_dir: user_dir.as_ref().map(|directory| directory.join("locks")),
                claude_sdk_config_dir: user_dir.clone(),
                claude_installation_id_path: user_dir.map(|directory| {
                    directory.join(providers::provider::claude::CLAUDE_INSTALLATION_ID_FILE)
                }),
                ..Default::default()
            },
        },
        context.model_catalog_dir.clone(),
        capacity,
    )
}

impl ProductionModel {
    pub fn reload(&self) -> Result<Arc<RoutedModel>, String> {
        let config = config::Config::load(&self.load_options).map_err(|error| error.to_string())?;
        compose_production_model(&config, self).map_err(|error| error.to_string())
    }
}

/// Models for projects other than the startup one, composed on first use from
/// each project's selected role profile and reloaded after every settings save.
#[derive(Clone)]
pub struct ProjectModels {
    base: ProductionModel,
    models: Arc<
        std::sync::Mutex<
            std::collections::BTreeMap<std::path::PathBuf, Arc<runtime::compose::SwitchableModel>>,
        >,
    >,
    /// The newest published catalog, so a model created later starts with it. Guarded by the
    /// `models` lock: publishing and creating a model never interleave.
    latest_catalog: Arc<std::sync::Mutex<Option<Arc<catalog::ModelCatalog>>>>,
}

impl ProjectModels {
    /// `base` supplies credentials and events; its project directory is replaced per project.
    pub fn new(base: ProductionModel) -> Self {
        Self {
            base,
            models: Arc::default(),
            latest_catalog: Arc::default(),
        }
    }

    fn context(&self, root: &std::path::Path) -> ProductionModel {
        ProductionModel {
            load_options: config::LoadOptions {
                project_dir: Some(root.to_path_buf()),
                ..self.base.load_options.clone()
            },
            ..self.base.clone()
        }
    }

    fn compose(&self, root: &std::path::Path) -> Arc<dyn runtime::AgentModel> {
        match self.context(root).reload() {
            Ok(model) => model,
            Err(error) => {
                tracing::error!(%error, root = %root.display(), "project model composition failed");
                Arc::new(runtime::compose::UnconfiguredModel)
            }
        }
    }

    /// The model runs of `root` use; the startup project keeps the runtime's own model.
    pub fn model_for(
        &self,
        root: &std::path::Path,
    ) -> Option<Arc<runtime::compose::SwitchableModel>> {
        if self.base.load_options.project_dir.as_deref() == Some(root) {
            return None;
        }
        let mut models = self
            .models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(Arc::clone(models.entry(root.to_path_buf()).or_insert_with(
            || {
                let model = Arc::new(runtime::compose::SwitchableModel::new(self.compose(root)));
                if let Some(catalog) = self
                    .latest_catalog
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                {
                    model.publish_model_catalog(catalog);
                }
                model
            },
        )))
    }

    /// Publishes refreshed models.dev data to every project model, existing or created later.
    /// Runs admitted before this call keep their output limits; no provider client,
    /// credential or cooldown is recomposed.
    pub fn publish_model_catalog(&self, catalog: Arc<catalog::ModelCatalog>) {
        let models = self
            .models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *self
            .latest_catalog
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(&catalog));
        for model in models.values() {
            model.publish_model_catalog(Arc::clone(&catalog));
        }
    }

    /// Recomposes one project's model after its configuration changed.
    pub fn reload(&self, root: &std::path::Path) -> Result<(), String> {
        let model = self
            .models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(root)
            .cloned();
        if let Some(model) = model {
            model.replace(self.context(root).reload()?);
        }
        Ok(())
    }

    /// Recomposes every project model after a user configuration change.
    pub fn reload_all(&self) -> Result<(), String> {
        let roots: Vec<_> = self
            .models
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        roots.iter().try_for_each(|root| self.reload(root))
    }

    pub fn resolver(&self) -> runtime::ProjectModelResolver {
        let models = self.clone();
        Arc::new(move |root| {
            models
                .model_for(root)
                .map(|model| model as Arc<dyn runtime::AgentModel>)
        })
    }
}

/// Recomposes the startup model and every project model after a settings save.
pub fn reload_models(
    main: Option<&(ProductionModel, Arc<runtime::compose::SwitchableModel>)>,
    projects: Option<&ProjectModels>,
    runtime: Option<&runtime::AgentRuntime>,
) -> Result<(), String> {
    let replacement = match main {
        Some((context, model)) => {
            let config =
                config::Config::load(&context.load_options).map_err(|error| error.to_string())?;
            let routed =
                compose_production_model(&config, context).map_err(|error| error.to_string())?;
            Some((model, config, routed))
        }
        None => None,
    };
    projects.map_or(Ok(()), ProjectModels::reload_all)?;
    if let Some((model, config, routed)) = replacement {
        model.replace(routed);
        if let Some(runtime) = runtime {
            runtime.reload_model_settings(&config);
        }
    }
    Ok(())
}

/// Publishes refreshed models.dev data to the startup model and every project model.
pub fn publish_model_catalog(
    main: Option<&(ProductionModel, Arc<runtime::compose::SwitchableModel>)>,
    projects: Option<&ProjectModels>,
    catalog: &Arc<catalog::ModelCatalog>,
) {
    if let Some((_, model)) = main {
        model.publish_model_catalog(Arc::clone(catalog));
    }
    if let Some(projects) = projects {
        projects.publish_model_catalog(Arc::clone(catalog));
    }
}

#[cfg(test)]
#[path = "models_tests.rs"]
mod models_tests;
