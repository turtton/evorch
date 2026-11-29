use runtime::{ChatForkSeed, Role, RunConfig, RunId, RunRestoreFailure, RuntimeError};
use workspace_state::SidebarStore;

use super::{CommandService, RejectKind};
use crate::areas::workspace::read_recorded_fork;

impl CommandService {
    pub(super) fn start_chat_root(
        &self,
        thread: &str,
        role: Role,
        prompt: String,
        config: RunConfig,
        seed: Option<ChatForkSeed>,
    ) -> Result<RunId, (RejectKind, String)> {
        let seeded = seed.is_some();
        if !seeded
            && let Some(path) = &self.sidebar_path
            && read_recorded_fork(&SidebarStore::new(path.clone()), thread)
                .map_err(|e| (RejectKind::Unavailable, e.to_string()))?
                .is_some()
        {
            if !self.runtime.has_run_store() {
                return Err((
                    RejectKind::Unavailable,
                    "cannot check this branch's saved chat history".into(),
                ));
            }
            if self
                .runtime
                .latest_chat_run(thread)
                .map_err(|e| (RejectKind::Unavailable, e.to_string()))?
                .is_none()
            {
                return Err((
                    RejectKind::Invalid,
                    "send a chat message before starting other work in this branch".into(),
                ));
            }
        }

        let _guard = self.handle.enter();
        self.runtime
            .delegate_chat_seeded(thread, role, prompt, config, seed)
            .map_err(|error| {
                let kind = match &error {
                    RuntimeError::RunRestoreFailed { reason, .. } if seeded => match reason {
                        RunRestoreFailure::ThreadDeleted(_) => RejectKind::NotFound,
                        RunRestoreFailure::StorageNotConfigured => RejectKind::Unavailable,
                        _ => RejectKind::RestoreBlocked,
                    },
                    _ => RejectKind::Failed,
                };
                (kind, error.to_string())
            })
    }
}
