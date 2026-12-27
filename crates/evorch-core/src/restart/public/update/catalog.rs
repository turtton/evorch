//! The Update entries of the local restart config, and the schema and platform a built core must fit.
use crate::restart::public::RestartSettings;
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

pub(in crate::restart::public) struct Unavailable;

pub struct UpdateCatalog {
    settings: Arc<RestartSettings>,
    running_schema: u32,
    platform: String,
    pub(super) limits: ProbeLimits,
}

impl UpdateCatalog {
    /// `settings` is shared with the planned-restart targets, which read the same file.
    pub fn new(
        settings: Arc<RestartSettings>,
        running_schema: u32,
        platform: String,
        limits: ProbeLimits,
    ) -> Self {
        Self {
            settings,
            running_schema,
            platform,
            limits,
        }
    }

    /// Checked against the schema and platform of this core's own description.
    pub fn running(
        settings: Arc<RestartSettings>,
        description: &core_launcher::handoff_description::HandoffDescription,
    ) -> Self {
        Self::new(
            settings,
            description.schema.maximum,
            description.platform.clone(),
            ProbeLimits::default(),
        )
    }

    /// Every call reads the file again: a target saved after the core started is usable at once.
    async fn settings(self: &Arc<Self>) -> Result<config::RestartConfig, Unavailable> {
        let settings = self.settings.clone();
        tokio::task::spawn_blocking(move || settings.reload().map(|(settings, _)| settings))
            .await
            .map_err(|_| Unavailable)?
            .map_err(|_| Unavailable)
    }

    pub(in crate::restart::public) async fn update_targets(
        self: &Arc<Self>,
    ) -> Result<Vec<String>, Unavailable> {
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
        self.settings.directory()
    }
    pub(super) fn running_schema(&self) -> u32 {
        self.running_schema
    }
    pub(super) fn platform(&self) -> &str {
        &self.platform
    }
}
