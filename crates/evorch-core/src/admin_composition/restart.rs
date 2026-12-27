//! Register the public adapter over the lifecycle's existing coordinator.
use super::Inputs;
#[cfg(target_os = "linux")]
mod finalization;
pub mod recipes;
pub mod targets;

pub(super) fn install(inputs: &Inputs<'_>) {
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    inputs.host.admin.install_restart(std::sync::Arc::new(
        crate::restart::public::PublicRestartCoordinator,
    ));
    #[cfg(target_os = "linux")]
    match install_linux(inputs) {
        Ok(()) => install_stop(inputs),
        // Registration is fail-closed. Do not publish a partly composed facade.
        Err(error) => tracing::warn!(%error, "restart leaf not installed"),
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    install_darwin(inputs);
}
/// The clean-stop ingress, registered once the restart leaf it reads its epoch from is in.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
fn install_stop(inputs: &Inputs<'_>) {
    if let Some(stop) = &inputs.stop {
        inputs
            .host
            .admin
            .install_clean_stop(std::sync::Arc::new(stop.clone()));
    }
}
/// The restart leaf answers only the status that a clean stop reads. Without the stop ingress
/// nothing is installed, so management stays unpublished instead of offering a stop that cannot
/// run. Update does not take part in publication: a missing Update leaf answers its own refusal.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn install_darwin(inputs: &Inputs<'_>) {
    let Some(stop) = &inputs.stop else {
        return;
    };
    inputs.host.admin.install_restart(std::sync::Arc::new(
        crate::restart::public::PublicRestartCoordinator::new(
            stop.coordinator().clone(),
            inputs.host.admin.epoch(),
        ),
    ));
    install_stop(inputs);
    if let Some(config_dir) = inputs.config_dir {
        match crate::handoff_description::describe() {
            Ok(description) => {
                let settings = std::sync::Arc::new(crate::restart::public::RestartSettings::new(
                    config_dir.to_path_buf(),
                ));
                let update = update_service(inputs, settings, &description);
                inputs.backend.install_update(std::sync::Arc::new(update));
            }
            Err(error) => tracing::warn!(%error, "update leaf not installed"),
        }
    }
}
/// All or nothing: Update is installed only together with the planned-restart leaf.
#[cfg(target_os = "linux")]
fn install_linux(inputs: &Inputs<'_>) -> Result<(), workbench_host::admin::AdminFailure> {
    let (handle, context) = inputs
        .finalization()
        .ok_or_else(finalization::unavailable)?;
    let description =
        crate::handoff_description::describe().map_err(|_| finalization::unavailable())?;
    let settings = std::sync::Arc::new(crate::restart::public::RestartSettings::new(
        context.options().config_dir().to_path_buf(),
    ));
    let update = update_service(inputs, settings.clone(), &description);
    install_planned(inputs, handle, context, settings, &description)?;
    inputs.backend.install_update(std::sync::Arc::new(update));
    Ok(())
}
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
fn update_service(
    inputs: &Inputs<'_>,
    settings: std::sync::Arc<crate::restart::public::RestartSettings>,
    description: &core_launcher::handoff::HandoffDescription,
) -> crate::restart::public::UpdateService {
    use crate::restart::public::{UpdateCatalog, UpdateService};
    let runtime = inputs.host.runtime.clone();
    UpdateService::new(
        inputs.host.admin.epoch(),
        std::sync::Arc::new(UpdateCatalog::running(settings, description)),
        std::sync::Arc::new(move || runtime.spawn_ledger()),
    )
}
#[cfg(target_os = "linux")]
fn install_planned(
    inputs: &Inputs<'_>,
    handle: &crate::lifecycle::finalization::FinalizationHandle,
    context: &crate::lifecycle::product_exit::ProductExitContext,
    settings: std::sync::Arc<crate::restart::public::RestartSettings>,
    description: &core_launcher::handoff::HandoffDescription,
) -> Result<(), workbench_host::admin::AdminFailure> {
    use crate::restart::public::{LiveUndisposedAdmission, PublicRestartCoordinator};
    use std::sync::Arc;
    let current = Arc::new(
        core_launcher::handoff::CurrentElf::record().map_err(|_| finalization::unavailable())?,
    );
    let targets = targets::build(settings, current, description);
    let owner = finalization::ProductFinalizationOwner::new(inputs, handle.clone(), context)?;
    handle
        .install_environment_builder(finalization::environment)
        .map_err(|_| finalization::unavailable())?;
    let core = handle.coordinator().clone();
    let epoch = inputs.host.admin.epoch();
    inputs
        .host
        .admin
        .install_restart(Arc::new(PublicRestartCoordinator::new(
            core.clone(),
            epoch,
            targets,
            Arc::new(recipes::HostRecipeSource::new(inputs.host)),
            Arc::new(LiveUndisposedAdmission {
                collector: inputs.graph_collector().clone(),
                core,
                epoch,
            }),
            Arc::new(owner),
        )));
    Ok(())
}

#[cfg(test)]
mod tests;
