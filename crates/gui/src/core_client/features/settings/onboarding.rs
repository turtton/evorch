//! First-run onboarding: a window whose first settings snapshot lists no provider (and no
//! problem with the file) opens the Providers screen by itself, and the first provider saved
//! there opens the Settings assistant. The Providers screen opens by itself only once per
//! window session (existing providers, a problem with the file, a closed screen, a finished
//! onboarding and a reconnect never open it again), while the wait for the first provider
//! outlives that screen: one registered later in the session still opens the assistant once.
use super::*;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Onboarding {
    /// The first snapshot of this session is not read yet.
    #[default]
    Undecided,
    /// The Providers screen was opened for the person; the first provider is awaited, whether
    /// or not the screen is still open. It is never opened by itself again.
    AwaitingProvider,
    /// Nothing more to offer in this session.
    Finished,
}

impl SettingsFeature {
    #[cfg(feature = "test-support")]
    pub(in crate::core_client) fn skip_onboarding(&mut self) {
        self.onboarding = Onboarding::Finished;
    }

    /// The snapshot is read before anything shows it, once, to decide the onboarding.
    pub(super) fn onboarding_reads_snapshot(&self) -> bool {
        self.onboarding == Onboarding::Undecided
    }

    /// Called after a snapshot is installed as `self.snapshot`.
    pub(super) fn onboarding_snapshot_arrived(&mut self) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let no_provider = snapshot.providers.is_empty();
        let sound = snapshot.problem.is_none();
        match self.onboarding {
            Onboarding::Undecided if no_provider && sound => {
                self.onboarding = Onboarding::AwaitingProvider;
                self.open_modal(SettingsTab::Providers);
            }
            Onboarding::Undecided => self.onboarding = Onboarding::Finished,
            Onboarding::AwaitingProvider if !no_provider => {
                self.onboarding = Onboarding::Finished;
                self.open_setup();
            }
            Onboarding::AwaitingProvider | Onboarding::Finished => {}
        }
    }
}
