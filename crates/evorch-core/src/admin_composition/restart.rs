//! Register the public adapter over the lifecycle's existing coordinator.
use super::Inputs;
pub mod recipes;
pub mod targets;

pub(super) fn install(inputs: &Inputs<'_>) {
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))))]
    inputs.host.admin.install_restart(std::sync::Arc::new(
        crate::restart::public::PublicRestartCoordinator,
    ));
    #[cfg(target_os = "linux")]
    if let Err(error) = install_linux(inputs) {
        // Registration is fail-closed. Do not publish a partly composed facade.
        tracing::warn!(%error, "restart leaf not installed");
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
/// All or nothing: the status-only restart leaf, clean stop and Update. The description is
/// computed here, once, before the core is Ready; Update and every later stop reuse it.
#[cfg(target_os = "linux")]
fn install_linux(inputs: &Inputs<'_>) -> Result<(), String> {
    let context = inputs.exit_context().ok_or("no product exit context")?;
    let stop = inputs.stop.as_ref().ok_or("no clean stop owner")?;
    let description = context.description().map_err(|error| error.to_string())?;
    let settings = std::sync::Arc::new(crate::restart::public::RestartSettings::new(
        context.options().config_dir().to_path_buf(),
    ));
    let update = update_service(inputs, settings, description);
    inputs.host.admin.install_restart(std::sync::Arc::new(
        crate::restart::public::status_only::PublicRestartCoordinator::new(
            stop.coordinator().clone(),
            inputs.host.admin.epoch(),
        ),
    ));
    install_stop(inputs);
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

#[cfg(test)]
mod tests;
