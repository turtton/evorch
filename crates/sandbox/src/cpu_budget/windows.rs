//! CPU policy for shell invocations. The shared policy resolver reads the
//! canonical run project, never the command's cwd or a replay clone.
use super::{PREPARE, ProjectLimit, project_resolution::ProjectCache};
use crate::SpawnLedger;
use std::{
    collections::HashMap,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Instant,
};
use windows_security::job::CpuQuota;

type Quota = OnceLock<Option<CpuQuota>>;

#[derive(Default)]
struct State {
    projects: ProjectCache,
    limits: HashMap<PathBuf, Arc<Quota>>,
}

pub(super) struct Budget {
    cores: NonZeroU32,
    project_limit: Arc<ProjectLimit>,
    ledger: SpawnLedger,
    global: Quota,
    state: Mutex<State>,
}

impl Budget {
    pub(super) fn new(
        cores: NonZeroU32,
        project_limit: Arc<ProjectLimit>,
        ledger: SpawnLedger,
    ) -> Self {
        Self {
            cores,
            project_limit,
            ledger,
            global: Quota::new(),
            state: Mutex::default(),
        }
    }

    fn global(&self) -> Option<&CpuQuota> {
        self.global.get_or_init(|| match CpuQuota::global(self.cores) {
            Ok(quota) => {
                if quota.inherited() {
                    tracing::info!("inherited Windows Job limits can further constrain shell CPU quotas");
                }
                Some(quota)
            }
            Err(error) => {
                tracing::warn!(%error, cores = %self.cores, "Windows shell CPU rate control unavailable");
                None
            }
        }).as_ref()
    }

    // Called on the blocking launch owner, before process creation. A
    // deadline on a project lookup must not discard the aggregate limit.
    pub(super) fn prepare(&self, root: Option<&Path>, end: Option<Instant>) -> Option<CpuQuota> {
        let global = self.global()?;
        let deadline = Instant::now() + PREPARE;
        let deadline = end.map_or(deadline, |end| end.min(deadline));
        let project = root.and_then(|path| self.project(global, path, deadline));
        Some(project.unwrap_or_else(|| global.clone()))
    }

    fn project(&self, global: &CpuQuota, root: &Path, deadline: Instant) -> Option<CpuQuota> {
        let (cell, worker) = self.state.lock().unwrap().projects.claim(root)?;
        if let Some(worker) = worker {
            let task = worker.task(root.to_owned(), self.project_limit.clone(), self.cores);
            let admission = self.ledger.admit().ok()?;
            if let Err(error) = admission.spawn_worker_thread("sandbox-project-cpu-limit", task) {
                tracing::warn!(%error, "cannot start CPU quota resolver");
                return None;
            }
        }
        let cores = cell.wait_until(deadline)?;
        if cores >= self.cores {
            return None;
        }
        // Initialize one shared kernel Job per narrowed project without
        // holding the map lock across a system call or a wait.
        let slot = self
            .state
            .lock()
            .unwrap()
            .limits
            .entry(root.to_owned())
            .or_default()
            .clone();
        slot.get_or_init(|| match global.project(cores) {
            Ok(quota) => Some(quota),
            Err(error) => {
                tracing::warn!(%error, %cores, "Windows project CPU quota unavailable, using global quota");
                None
            }
        }).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn concurrent_commands_resolve_one_project_limit_and_share_its_job() {
        let ledger = SpawnLedger::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let budget = Arc::new(Budget::new(
            NonZeroU32::new(4).unwrap(),
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::SeqCst);
                Some(NonZeroU32::MIN)
            }),
            ledger.clone(),
        ));
        let start = || {
            let budget = budget.clone();
            tokio::task::spawn_blocking(move || {
                budget.prepare(Some(Path::new(r"C:\project")), None)
            })
        };
        let (first, second) = tokio::join!(start(), start());
        assert!(first.unwrap().is_some() && second.unwrap().is_some());
        ledger.close_fence();
        ledger.join_workers().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(budget.state.lock().unwrap().limits.len(), 1);
        assert!(ledger.workers().is_empty());
    }

    #[test]
    fn unsupported_cpu_control_does_not_resolve_project_configuration() {
        let budget = Budget::new(
            NonZeroU32::MIN,
            Arc::new(|_| panic!("quota disabled")),
            SpawnLedger::new(),
        );
        budget.global.set(None).unwrap();
        assert!(
            budget
                .prepare(Some(Path::new(r"C:\project")), None)
                .is_none()
        );
    }
}
