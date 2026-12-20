//! Local-file allowlist and #710's three-stage target checks. No wire paths.
use super::*;
use config::RestartTargetConfig;
use core_launcher::handoff::{
    ProbeLimits, ProtocolMismatch,
    targets::{RestartTarget, TargetRequirements, TargetSelection},
};
use std::{
    future::Future,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) enum TargetPlan {
    Fixed(Box<RestartTarget>),
    Resolve(CommandPlan),
}
pub(super) struct CommandPlan {
    pub(super) argv: Vec<String>,
    pub(super) suffix: PathBuf,
    pub(super) budget: Duration,
    preparation_timeout: Duration,
}
#[cfg(target_os = "linux")]
pub(super) struct UpdatePlan {
    pub(super) argv: Vec<String>,
    pub(super) gui_suffix: PathBuf,
    pub(super) core_suffix: PathBuf,
    pub(super) budget: Duration,
    pub(super) hold_secs: u32,
}
pub struct Requirements {
    pub handoff: u32,
    pub restart: u32,
    pub snapshot: u32,
    pub storage_schema: u32,
    pub protocol: u32,
    pub platform: String,
}
struct Catalog {
    settings: Option<config::RestartConfig>,
    revision: Revision,
}
/// Listing reads local config only: neither ELF hash nor probe is performed.
pub struct LocalTargets {
    directory: PathBuf,
    pub(super) current: Arc<core_launcher::handoff::CurrentImage>,
    requirements: Requirements,
    pub(super) limits: ProbeLimits,
    catalog: Mutex<Catalog>,
}
impl LocalTargets {
    pub fn new(
        directory: PathBuf,
        current: Arc<core_launcher::handoff::CurrentImage>,
        requirements: Requirements,
        limits: ProbeLimits,
    ) -> Self {
        Self {
            directory,
            current,
            requirements,
            limits,
            catalog: Mutex::new(Catalog {
                settings: None,
                revision: Revision(0),
            }),
        }
    }
    async fn reload(self: &Arc<Self>) -> Result<(config::RestartConfig, Revision), AdminFailure> {
        let owner = self.clone();
        tokio::task::spawn_blocking(move || owner.reload_sync())
            .await
            .map_err(|_| failed())?
    }
    fn reload_sync(&self) -> Result<(config::RestartConfig, Revision), AdminFailure> {
        let settings =
            config::Config::load_restart_settings(&self.directory).map_err(|_| invalid())?;
        // The same filtered catalog drives listing and every later check.
        // Command resolvers and updates require their own execution policy.
        #[cfg(windows)]
        let settings = {
            let mut settings = settings;
            settings
                .targets
                .retain(|_, entry| matches!(entry, RestartTargetConfig::Fixed { .. }));
            settings
        };
        let mut catalog = self.catalog.lock().unwrap();
        if catalog.settings.as_ref() != Some(&settings) {
            catalog.revision = Revision(catalog.revision.get().checked_add(1).ok_or_else(failed)?);
            catalog.settings = Some(settings.clone());
        }
        Ok((settings, catalog.revision))
    }
    /// Every call reads the file again: a target saved after the core started is usable at once.
    #[cfg(target_os = "linux")]
    pub(super) async fn update_targets(self: &Arc<Self>) -> Result<Vec<String>, AdminFailure> {
        let (settings, _) = self.reload().await?;
        Ok(settings
            .targets
            .iter()
            .filter(|(_, target)| matches!(target, RestartTargetConfig::Update { .. }))
            .map(|(name, _)| name.clone())
            .collect())
    }
    #[cfg(target_os = "linux")]
    pub(super) async fn update_target(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<Option<UpdatePlan>, AdminFailure> {
        let (settings, _) = self.reload().await?;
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
                hold_secs: u32::try_from(settings.update_hold_secs).map_err(|_| invalid())?,
            }),
            _ => None,
        })
    }
    #[cfg(target_os = "linux")]
    pub(super) fn directory(&self) -> &Path {
        &self.directory
    }
    #[cfg(target_os = "linux")]
    pub(super) fn running_schema(&self) -> u32 {
        self.requirements.storage_schema
    }
    #[cfg(target_os = "linux")]
    pub(super) fn platform(&self) -> &str {
        &self.requirements.platform
    }
    pub(super) async fn targets(
        self: &Arc<Self>,
        epoch: InstanceEpoch,
    ) -> Result<RestartTargets, AdminFailure> {
        let (settings, revision) = self.reload().await?;
        let targets = std::iter::once("current")
            .chain(
                settings
                    .targets
                    .iter()
                    .filter(|(_, target)| !matches!(target, RestartTargetConfig::Update { .. }))
                    .map(|(name, _)| name.as_str()),
            )
            .map(|name| {
                Ok(RestartTargetView {
                    id: admin_id(name)?,
                    revision,
                })
            })
            .collect::<Result<Vec<_>, AdminFailure>>()?;
        Ok(RestartTargets {
            core_epoch: epoch,
            revision,
            targets,
            truncated: false,
        })
    }
    pub(super) async fn prepare(
        self: &Arc<Self>,
        binding: &RestartBinding,
    ) -> Result<TargetPlan, AdminFailure> {
        let (settings, revision) = self.reload().await?;
        if revision != binding.target_revision {
            return Err(refused(
                RestartRefusalReason::TargetChanged,
                "restart target catalog revision changed",
            ));
        }
        let timeout = Duration::from_secs(settings.timeout_secs);
        let path = match settings.target(binding.target_id.as_str()).map_err(|_| {
            refused(
                RestartRefusalReason::TargetChanged,
                "restart target ID is no longer configured",
            )
        })? {
            None => None,
            Some(RestartTargetConfig::Fixed { path }) => Some(path.as_path()),
            Some(RestartTargetConfig::Update { .. }) => {
                return Err(refused(
                    RestartRefusalReason::TargetChanged,
                    "restart target ID is not a restart target",
                ));
            }
            Some(RestartTargetConfig::Command {
                argv,
                result_suffix,
                resolve_timeout_secs,
            }) => {
                return Ok(TargetPlan::Resolve(CommandPlan {
                    argv: argv.clone(),
                    suffix: result_suffix.clone(),
                    budget: Duration::from_secs(*resolve_timeout_secs),
                    preparation_timeout: timeout,
                }));
            }
        };
        RestartTarget::preflight(
            TargetSelection {
                id: binding.target_id.as_str(),
                configured_path: path,
                timeout,
            },
            &self.current,
            self.requirements(),
            self.limits,
            std::future::pending(),
        )
        .await
        .map(|target| TargetPlan::Fixed(Box::new(target)))
        .map_err(|error| {
            incompatible(
                &error,
                self.requirements.restart,
                self.requirements.snapshot,
            )
        })
    }

    /// The cause stays an `io::Error`: the resolver path only logs it, since
    /// the request was already acknowledged.
    pub(super) async fn preflight_resolved(
        &self,
        binding: &RestartBinding,
        plan: &CommandPlan,
        output: &Path,
        cancel: impl Future<Output = ()>,
    ) -> io::Result<RestartTarget> {
        let path = output.join(&plan.suffix);
        RestartTarget::preflight_resolved(
            TargetSelection {
                id: binding.target_id.as_str(),
                configured_path: Some(&path),
                timeout: plan.preparation_timeout,
            },
            output,
            &self.current,
            self.requirements(),
            self.limits,
            cancel,
        )
        .await
    }

    fn requirements(&self) -> TargetRequirements<'_> {
        TargetRequirements {
            handoff: self.requirements.handoff,
            restart: self.requirements.restart,
            snapshot: self.requirements.snapshot,
            storage_schema: self.requirements.storage_schema,
            protocol: self.requirements.protocol,
            platform: &self.requirements.platform,
        }
    }
    pub(super) async fn recheck_catalog(
        self: &Arc<Self>,
        binding: &RestartBinding,
    ) -> Result<(), AdminFailure> {
        let (_, revision) = self.reload().await?;
        if revision != binding.target_revision || !self.matches(binding) {
            return Err(refused(
                RestartRefusalReason::TargetChanged,
                "restart target catalog revision changed",
            ));
        }
        Ok(())
    }

    pub(super) fn check_at_exec(&self, binding: &RestartBinding) -> io::Result<()> {
        let (_, revision) = self
            .reload_sync()
            .map_err(|_| io::Error::other("restart target catalog unavailable"))?;
        if revision != binding.target_revision || !self.matches(binding) {
            return Err(io::Error::other("restart target catalog revision changed"));
        }
        Ok(())
    }
    pub(super) fn matches(&self, binding: &RestartBinding) -> bool {
        let catalog = self.catalog.lock().unwrap();
        catalog.revision == binding.target_revision
            && catalog
                .settings
                .as_ref()
                .is_some_and(|settings| settings.target(binding.target_id.as_str()).is_ok())
    }
}

/// Only the two protocol numbers are shown; the error's own text, which may
/// describe a path or probe output, never is.
pub(super) fn protocol_mismatch_text(mismatch: ProtocolMismatch) -> String {
    format!(
        "{} running core v{}, restart target v{}. A cold restart is required. Cleanly stop the running core, wait for it to exit, then cold-start the target build.",
        workbench_protocol::namespaces::lifecycle::restart::PROTOCOL_MISMATCH_PREFIX,
        mismatch.required,
        mismatch.target
    )
}

fn incompatible(cause: &io::Error, restart_format: u32, snapshot_format: u32) -> AdminFailure {
    let message = if let Some(mismatch) = ProtocolMismatch::of(cause) {
        protocol_mismatch_text(mismatch)
    } else {
        format!(
            "restart target executable or handoff format is incompatible (snapshot format {snapshot_format} required; restart transaction format {restart_format} required)"
        )
    };
    classified(
        error(ErrorCode::InvalidRequest, &message),
        RestartRefusalReason::TargetExecutableChanged,
    )
}
