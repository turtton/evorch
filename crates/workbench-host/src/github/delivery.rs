//! What the host says about a binding when the runtime delivers notices to its intake thread, or
//! candidates and replies on its lead's side.

use std::path::Path;
use std::sync::Arc;

use config::GithubBinding;
use runtime::github_delivery::{GithubDeliverySink, GithubDeliveryView};
use storage::github_binding::GithubExpect;

use super::authority::{self, Select};
use super::host::GithubHost;
use super::observe::GithubObservation;
use crate::discord_binding::canonical;

/// The project root of a binding as a candidate stores it and a view names it: canonical, or as
/// written when it cannot be resolved.
pub(super) fn project_key(project_root: &Path) -> String {
    canonical(project_root)
        .unwrap_or_else(|| project_root.to_owned())
        .to_string_lossy()
        .into_owned()
}

impl GithubHost {
    /// The view of `binding` as `observation` has it, when it is enabled, present and names an
    /// intake thread.
    fn view_of(
        &self,
        observation: &GithubObservation,
        key: &str,
        binding: &GithubBinding,
    ) -> Option<GithubDeliveryView> {
        let intake_thread = binding.intake_thread.clone().filter(|_| binding.enabled)?;
        let row = observation
            .rows
            .iter()
            .find(|row| row.binding_key == key && !row.removed)?;
        Some(GithubDeliveryView {
            expect: GithubExpect {
                binding_key: key.to_owned(),
                generation: row.generation,
                config_revision: row.config_revision,
            },
            repos: binding.repos.clone(),
            ignore: binding.ignore.clone(),
            blocked: binding.blocked.clone(),
            wakes_per_hour: u32::from(binding.intake_wakes_per_hour),
            viewer: self.viewer(),
            lead_thread: binding
                .conversation_thread
                .clone()
                .filter(|lead| *lead != intake_thread),
            project_key: project_key(&binding.project_root),
            intake_thread,
        })
    }

    /// The binding `key` and its view, for the lead's side: one fresh observation, and only while
    /// the intake authority holds that very binding current over its project and intake thread.
    /// A Discord binding that took one of its threads, for one, leaves no current authority
    /// although nothing of `[github]` changed.
    pub(super) fn current_binding(&self, key: &str) -> Option<(GithubBinding, GithubDeliveryView)> {
        let observation = self.observe().ok()?;
        let binding = observation.settings.bindings.get(key)?;
        let view = self.view_of(&observation, key, binding)?;
        let current = authority::current(&self.parts, Select::Thread(&view.intake_thread))?;
        (current.key == key
            && canonical(&binding.project_root) == Some(current.root)
            && current.thread == view.intake_thread
            && current.generation.get() == view.expect.generation)
            .then(|| (binding.clone(), view))
    }
}

pub(crate) struct GithubDeliverySinkImpl {
    pub(crate) host: Arc<GithubHost>,
}

impl GithubDeliverySink for GithubDeliverySinkImpl {
    /// One fresh observation, which commits whatever the file now says before it is judged.
    fn view(&self, thread: &str) -> Option<GithubDeliveryView> {
        let observation = self.host.observe().ok()?;
        let (key, binding) = observation.settings.bindings.iter().find(|(_, binding)| {
            binding.enabled && binding.intake_thread.as_deref() == Some(thread)
        })?;
        self.host.view_of(&observation, key, binding)
    }

    fn binding_view(&self, binding_key: &str) -> Option<GithubDeliveryView> {
        self.host.current_binding(binding_key).map(|(_, view)| view)
    }
}
