use super::{ProjectLimit, remaining};
use std::{
    collections::HashMap,
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

const MAX_IN_FLIGHT: usize = 2;

#[derive(Default)]
pub(super) struct ProjectCache {
    roots: HashMap<PathBuf, Arc<Resolution>>,
    active: Arc<AtomicUsize>,
}

impl ProjectCache {
    pub(super) fn claim(
        &mut self,
        root: &Path,
    ) -> Option<(Arc<Resolution>, Option<ResolverWorker>)> {
        if let Some(cell) = self.roots.get(root)
            && *cell.outcome.lock().unwrap() != Outcome::Finished(None)
        {
            return Some((cell.clone(), None));
        }
        self.active
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |active| {
                (active < MAX_IN_FLIGHT).then_some(active + 1)
            })
            .ok()?;
        // A failed attempt's waiters keep its cell, so a retry cannot make
        // them wait for a second worker.
        let cell = Arc::new(Resolution {
            outcome: Mutex::new(Outcome::Resolving),
            changed: Condvar::new(),
        });
        self.roots.insert(root.to_owned(), cell.clone());
        let worker = ResolverWorker {
            cell: cell.clone(),
            active: self.active.clone(),
            result: None,
        };
        Some((cell, Some(worker)))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn active(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn get(&self, root: &Path) -> Option<Arc<Resolution>> {
        self.roots.get(root).cloned()
    }
}

#[derive(PartialEq, Eq)]
enum Outcome {
    Resolving,
    Finished(Option<NonZeroU32>),
}

pub(super) struct Resolution {
    outcome: Mutex<Outcome>,
    changed: Condvar,
}

impl Resolution {
    pub(super) fn wait_until(&self, deadline: Instant) -> Option<NonZeroU32> {
        let mut outcome = self.outcome.lock().unwrap();
        loop {
            let time_left = remaining(deadline).ok()?;
            if let Outcome::Finished(cores) = *outcome {
                return cores;
            }
            (outcome, _) = self.changed.wait_timeout(outcome, time_left).unwrap();
        }
    }
}

pub(super) struct ResolverWorker {
    cell: Arc<Resolution>,
    active: Arc<AtomicUsize>,
    result: Option<NonZeroU32>,
}

impl ResolverWorker {
    #[cfg(target_os = "linux")]
    pub(super) fn start(self, root: PathBuf, resolve: Arc<ProjectLimit>, cap: NonZeroU32) {
        // This read-only worker may outlive both the waiters and the Budget.
        // It owns no manager, ledger or placement, and shutdown does not join it.
        let _ = std::thread::Builder::new()
            .name("sandbox-project-cpu-limit".into())
            .spawn(self.task(root, resolve, cap));
    }

    pub(super) fn task(
        mut self,
        root: PathBuf,
        resolve: Arc<ProjectLimit>,
        cap: NonZeroU32,
    ) -> impl FnOnce() + Send {
        move || {
            let cores = resolve(&root).unwrap_or(cap).min(cap);
            self.result = Some(cores);
            // Keep the same cleanup path when the resolver panics or spawn
            // drops this task without executing it.
            drop(self);
        }
    }
}

impl Drop for ResolverWorker {
    fn drop(&mut self) {
        let mut outcome = self.cell.outcome.lock().unwrap();
        // A waiter observing completion must also see that the slot is reusable.
        self.active.fetch_sub(1, Ordering::Relaxed);
        *outcome = Outcome::Finished(self.result);
        self.cell.changed.notify_all();
    }
}
