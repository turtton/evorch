//! The Update entries of the local restart config, and the schema and platform a built core must fit.
use config::RestartTargetConfig;
use core_launcher::handoff::ProbeLimits;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

pub(super) struct UpdatePlan {
    pub(super) argv: Vec<String>,
    pub(super) gui_suffix: PathBuf,
    pub(super) core_suffix: PathBuf,
    pub(super) budget: Duration,
    pub(super) hold_secs: u32,
}

pub(super) struct Unavailable;

pub struct UpdateCatalog {
    directory: PathBuf,
    running_schema: u32,
    platform: String,
    pub(super) limits: ProbeLimits,
}

impl UpdateCatalog {
    pub fn new(
        directory: PathBuf,
        running_schema: u32,
        platform: String,
        limits: ProbeLimits,
    ) -> Self {
        Self {
            directory,
            running_schema,
            platform,
            limits,
        }
    }

    pub fn running(directory: PathBuf) -> Result<Self, workbench_host::bootstrap::BootstrapError> {
        let description = crate::handoff_description::describe()?;
        Ok(Self::new(
            directory,
            description.schema.maximum,
            description.platform,
            ProbeLimits::default(),
        ))
    }

    /// Every call reads the file again: a target saved after the core started is usable at once.
    async fn settings(self: &Arc<Self>) -> Result<config::RestartConfig, Unavailable> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || {
            config::Config::load_restart_settings(&owner.directory).map_err(|_| Unavailable)
        })
        .await
        .map_err(|_| Unavailable)?
    }

    pub(super) async fn update_targets(self: &Arc<Self>) -> Result<Vec<String>, Unavailable> {
        let settings = self.settings().await?;
        Ok(settings
            .targets
            .iter()
            .filter(|(_, target)| matches!(target, RestartTargetConfig::Update { .. }))
            .map(|(name, _)| name.clone())
            .collect())
    }

    pub(super) async fn update_target(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<Option<UpdatePlan>, Unavailable> {
        let settings = self.settings().await?;
        Ok(match settings.targets.get(id) {
            Some(RestartTargetConfig::Update {
                argv,
                gui_suffix,
                core_suffix,
                resolve_timeout_secs,
            }) => Some(UpdatePlan {
                argv: argv.clone(),
                gui_suffix: gui_suffix.clone(),
                core_suffix: core_suffix.clone(),
                budget: Duration::from_secs(*resolve_timeout_secs),
                hold_secs: u32::try_from(settings.update_hold_secs).map_err(|_| Unavailable)?,
            }),
            _ => None,
        })
    }

    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }
    pub(super) fn running_schema(&self) -> u32 {
        self.running_schema
    }
    pub(super) fn platform(&self) -> &str {
        &self.platform
    }
}
