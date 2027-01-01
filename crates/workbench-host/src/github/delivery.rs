//! What the host says about an intake thread's binding when the runtime delivers notices.

use std::sync::Arc;

use runtime::github_delivery::{GithubDeliverySink, GithubDeliveryView};
use storage::github_binding::GithubExpect;

use super::host::GithubHost;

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
        let row = observation
            .rows
            .iter()
            .find(|row| row.binding_key == *key && !row.removed)?;
        Some(GithubDeliveryView {
            expect: GithubExpect {
                binding_key: key.clone(),
                generation: row.generation,
                config_revision: row.config_revision,
            },
            repos: binding.repos.clone(),
            ignore: binding.ignore.clone(),
            blocked: binding.blocked.clone(),
            wakes_per_hour: u32::from(binding.intake_wakes_per_hour),
            viewer: self.host.viewer(),
        })
    }
}
