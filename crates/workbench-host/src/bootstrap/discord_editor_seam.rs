//! Test-only: put a FAKE keyring and a FAKE answer of Discord's `GET /users/@me` behind the
//! production Discord token operations and settings form. Everything else (the ingress, the
//! authority, the operations, the settings writer, the typed save) is production code; only the
//! keyring a token is stored in and the owner of a token are the test's. No real keyring, no
//! real Discord and no real token is involved.
//!
//! The parts travel in a task-local of the future that opens the host, so no signature of the
//! bootstrap functions changes and a test that does not use this entry sees nothing.
use super::{BootstrapError, BootstrapOptions, BootstrappedHost, TestSeams};
use crate::discord::editor::KeyringOpener;
use crate::discord::identity::BotIdentity;
use std::sync::Arc;

type Parts = (Arc<dyn BotIdentity>, KeyringOpener);

tokio::task_local! {
    static INJECTED: Parts;
}

pub(super) fn injected() -> Option<Parts> {
    INJECTED.try_with(Clone::clone).ok()
}

impl BootstrappedHost {
    /// [`Self::open_with_test_seams`] with `identity` naming the owner of every candidate token
    /// and `keyring` as the keyring the Discord bot tokens are stored in.
    ///
    /// # Errors
    /// As [`Self::open_with_test_seams`].
    pub async fn open_with_discord_editor_for_test(
        options: BootstrapOptions,
        seams: TestSeams,
        identity: Arc<dyn BotIdentity>,
        keyring: KeyringOpener,
    ) -> Result<Self, BootstrapError> {
        INJECTED
            .scope(
                (identity, keyring),
                Self::open_with_test_seams(options, seams),
            )
            .await
    }
}
