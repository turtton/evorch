//! Publish recovered roots without holding CommandHost through activation.
use super::{CommandService, ThreadBinding};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

/// A temporary admission fence, not a binding or execution capability. Dropping
/// it on error, unwind or cancellation unblocks the thread without publishing.
pub struct RootRecoveryGuard {
    pending: PendingRoots,
    invalidated: Arc<AtomicBool>,
    bindings: Vec<(String, ThreadBinding)>,
}
pub(super) type PendingRoots = Arc<Mutex<BTreeMap<String, Arc<AtomicBool>>>>;

/// Allows restart to recheck the recovery fence without the command host.
#[derive(Clone)]
pub struct RootRecoveryActivity(PendingRoots);

impl RootRecoveryActivity {
    pub fn in_flight(&self) -> bool {
        !self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}

impl RootRecoveryGuard {
    pub(crate) fn invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Acquire)
    }
}

impl Drop for RootRecoveryGuard {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (thread, _) in &self.bindings {
            pending.remove(thread);
        }
    }
}
impl CommandService {
    pub fn observe_root_recovery(&self) -> RootRecoveryActivity {
        RootRecoveryActivity(self.recovering_roots.clone())
    }

    pub fn root_recovery_pending(&self, thread: &str) -> bool {
        self.recovering_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(thread)
    }

    /// The core supplies only current-directory roots validated by recovery's
    /// current authority. Refuse a concurrent command's newer root, never replace it.
    pub fn begin_root_recovery(
        &self,
        bindings: Vec<(String, ThreadBinding)>,
    ) -> Result<RootRecoveryGuard, String> {
        let mut pending = self
            .recovering_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut threads = BTreeSet::new();
        for (thread, binding) in &bindings {
            if !threads.insert(thread.clone())
                || pending.contains_key(thread)
                || self
                    .bindings
                    .root_of(thread)
                    .is_some_and(|root| root != binding.root)
            {
                return Err("conversation binding changed during recovery".into());
            }
        }
        let invalidated = Arc::new(AtomicBool::new(false));
        pending.extend(
            threads
                .into_iter()
                .map(|thread| (thread, invalidated.clone())),
        );
        Ok(RootRecoveryGuard {
            pending: self.recovering_roots.clone(),
            invalidated,
            bindings,
        })
    }

    pub(crate) fn invalidate_root_recovery(&self, thread: &str) {
        if let Some(invalidated) = self
            .recovering_roots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(thread)
        {
            invalidated.store(true, Ordering::Release);
        }
    }

    /// Call only after full activation ACK. The caller holds CommandHost for this
    /// short publication; send cannot observe an unfenced gap before the binding.
    pub fn complete_root_recovery(&mut self, guard: RootRecoveryGuard) {
        assert!(Arc::ptr_eq(&guard.pending, &self.recovering_roots));
        for (thread, binding) in &guard.bindings {
            self.bindings.rebind_conversation_root(thread, binding.root);
            self.bindings.chat_runs.insert(thread.clone(), binding.root);
            if let Some(root) = &binding.project_root {
                self.bindings
                    .thread_roots
                    .insert(thread.clone(), root.clone());
            }
            if let Some(project) = &binding.goal_project {
                self.bindings
                    .goal_projects
                    .insert(thread.clone(), project.clone());
            }
        }
        self.publish_lane_bindings();
        drop(guard);
    }
}
