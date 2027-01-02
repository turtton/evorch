//! The GitHub intake host. No product build composes one: installing it is a test entry, and a
//! product build's [`intake_config`] and [`observe_saved`] do nothing.

#[cfg(any(test, feature = "test-support"))]
pub(crate) use enabled::*;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use storage::github_notice::ViewerFence;

#[cfg(test)]
type Hook = Box<dyn FnOnce() + Send>;

/// Pauses inside an observation, to fix the order of two of them.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ObserveHooks {
    pub(crate) before_lock: std::sync::Mutex<Option<Hook>>,
    pub(crate) after_read: std::sync::Mutex<Option<Hook>>,
    /// How many observations were made.
    pub(crate) observations: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl ObserveHooks {
    fn run(hook: &std::sync::Mutex<Option<Hook>>) {
        let hook = hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    pub(super) fn before_lock(&self) {
        self.observations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self::run(&self.before_lock);
    }

    pub(super) fn after_read(&self) {
        Self::run(&self.after_read);
    }
}

#[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
pub(crate) struct GithubHost {
    pub(super) parts: super::authority::Parts,
    pub(super) storage: storage::StorageHandle,
    /// Held from the read of the file to the commit of what it said. The authority never
    /// takes it.
    pub(super) observe_lock: std::sync::Mutex<()>,
    pub(super) state_reported: std::sync::atomic::AtomicBool,
    /// Who `@me` stands for, as this process last resolved it. Never held across an await or
    /// with another lock.
    viewer: Mutex<Option<String>>,
    /// Moves, under `viewer`, whenever that account changes.
    viewer_epoch: Arc<AtomicU64>,
    /// Names this host in the comment ledger: a `sending` row of another one is never settled.
    pub(super) core_epoch: String,
    /// What the intake runs read in this process. Never held with another lock.
    pub(super) evidence: super::evidence::ReadEvidence,
    /// Wakes the poll task to observe again.
    pub(super) wake: tokio::sync::Notify,
    #[cfg(test)]
    poller: Mutex<Option<enabled::Polling>>,
    #[cfg(test)]
    pub(super) hooks: ObserveHooks,
}

#[cfg_attr(not(test), allow(dead_code))]
impl GithubHost {
    /// The resolved account, its epoch and the host's current epoch, read together.
    pub(super) fn viewer(&self) -> Option<(String, u64, Arc<AtomicU64>)> {
        let (viewer, fence) = self.viewer_with_fence();
        viewer.map(|login| (login, fence.expected(), self.viewer_epoch.clone()))
    }

    /// The account, resolved or not, and the fence of its epoch, read together.
    pub(super) fn viewer_with_fence(&self) -> (Option<String>, ViewerFence) {
        let viewer = self.viewer.lock().unwrap_or_else(PoisonError::into_inner);
        (viewer.clone(), self.viewer_fence())
    }

    /// A fence of the epoch as it is now.
    pub(super) fn viewer_fence(&self) -> ViewerFence {
        let epoch = self.viewer_epoch.load(Ordering::SeqCst);
        ViewerFence::new(self.viewer_epoch.clone(), epoch)
    }

    /// Only the poll task calls this, from a valid answer about the viewer.
    pub(super) fn set_viewer(&self, login: &str) {
        let mut viewer = self.viewer.lock().unwrap_or_else(PoisonError::into_inner);
        if viewer.as_deref() != Some(login) {
            *viewer = Some(login.to_owned());
            self.viewer_epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
mod enabled {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
    #[cfg(test)]
    use tokio::{sync::watch, task::JoinHandle};

    use runtime::github_intake::INTAKE_CATEGORY;
    use runtime::{AgentRuntime, RunConfig, RunPurpose};
    use storage::StorageHandle;

    use super::GithubHost;
    use crate::github::authority::{self, GithubAuthority, Parts, Select};
    use crate::github::designation;

    type Hosts = Mutex<Vec<(PathBuf, Weak<GithubHost>)>>;

    fn hosts() -> MutexGuard<'static, Vec<(PathBuf, Weak<GithubHost>)>> {
        static HOSTS: Hosts = Mutex::new(Vec::new());
        HOSTS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hosts_of(dir: &Path) -> Vec<Arc<GithubHost>> {
        hosts()
            .iter()
            .filter(|(registered, _)| registered == dir)
            .filter_map(|(_, host)| host.upgrade())
            .collect()
    }

    /// Takes `host` out of the registry, as a core that went away is.
    #[cfg(test)]
    pub(crate) fn forget_host_for_test(dir: &Path, host: &Arc<GithubHost>) {
        hosts().retain(|(registered, weak)| {
            registered != dir || !std::ptr::eq(weak.as_ptr(), Arc::as_ptr(host))
        });
    }

    /// Composes the host of `dir` over `runtime`: observes once and declares the authority.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn install(
        runtime: &AgentRuntime,
        dir: &Path,
        storage: StorageHandle,
    ) -> Arc<GithubHost> {
        let host = Arc::new(GithubHost {
            parts: Parts {
                dir: dir.to_owned(),
                sidebar: dir.join("sidebar.json"),
                runtime: runtime.downgrade(),
            },
            storage,
            observe_lock: Mutex::new(()),
            state_reported: Default::default(),
            viewer: Mutex::default(),
            viewer_epoch: Default::default(),
            core_epoch: format!("gcore-{}", uuid::Uuid::new_v4().simple()),
            evidence: Default::default(),
            wake: Default::default(),
            #[cfg(test)]
            poller: Mutex::default(),
            #[cfg(test)]
            hooks: Default::default(),
        });
        {
            let mut hosts = hosts();
            hosts.retain(|(_, host)| host.strong_count() > 0);
            hosts.push((dir.to_owned(), Arc::downgrade(&host)));
        }
        host.observe_and_report();
        runtime.declare_github_intake(Arc::new(GithubAuthority(host.parts.clone())));
        host
    }

    /// Binds `tool` to a read sink of `host`.
    #[cfg(test)]
    pub(crate) fn install_read(
        host: &Arc<GithubHost>,
        runtime: &AgentRuntime,
        tool: &runtime::github_tools::GithubReadTool,
        gh: crate::github::gh::GhClient,
    ) -> bool {
        let sink = crate::github::read::GithubReadSink::new(host.clone(), gh);
        tool.bind(runtime, Arc::new(sink))
    }

    /// Settles what other hosts left `sending` and binds `tool` to a comment sink of `host`.
    #[cfg(test)]
    pub(crate) fn install_comment(
        host: &Arc<GithubHost>,
        runtime: &AgentRuntime,
        tool: &runtime::github_tools::GithubCommentTool,
        gh: crate::github::gh::GhClient,
    ) -> bool {
        let clock = crate::github::comment::system_clock();
        if host
            .storage
            .settle_orphaned_github_comments(host.core_epoch.clone(), clock())
            .is_err()
        {
            return false;
        }
        let sink = crate::github::comment::GithubCommentSink::new(host.clone(), gh, clock);
        tool.bind(runtime, Arc::new(sink))
    }

    /// Binds the propose and `intake_read` tools to `sink`, the one `github_read` uses: they
    /// share its windows of reads.
    #[cfg(test)]
    pub(crate) fn install_candidates(
        runtime: &AgentRuntime,
        sink: Arc<crate::github::read::GithubReadSink>,
        propose: &runtime::github_candidate_tools::GithubProposeTool,
        intake_read: &runtime::github_candidate_tools::IntakeReadTool,
    ) -> bool {
        propose.bind(runtime, sink.clone()) && intake_read.bind(runtime, sink)
    }

    /// A started poll task and how it is told to stop.
    #[cfg(test)]
    pub(crate) struct Polling {
        stop: watch::Sender<bool>,
        task: JoinHandle<()>,
    }

    /// Declares the host's view as the runtime's delivery sink.
    #[cfg(test)]
    pub(crate) fn install_delivery(host: &Arc<GithubHost>, runtime: &AgentRuntime) {
        let sink = crate::github::delivery::GithubDeliverySinkImpl { host: host.clone() };
        runtime.declare_github_delivery(Arc::new(sink));
    }

    /// Starts the poll task of `host` over `gh`. False when the host already holds one.
    #[cfg(test)]
    pub(crate) fn start_poller(host: &Arc<GithubHost>, gh: crate::github::gh::GhClient) -> bool {
        let mut polling = host.poller.lock().unwrap_or_else(PoisonError::into_inner);
        if polling.is_some() {
            return false;
        }
        let poller = crate::github::poll::Poller::new(host.clone(), gh);
        let (stop, mut stopped) = watch::channel(false);
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = stopped.changed() => {}
                () = poller.run() => {}
            }
        });
        *polling = Some(Polling { stop, task });
        true
    }

    /// Stops the poll task and waits for it. A call in flight is dropped and its round is not
    /// committed.
    #[cfg(test)]
    pub(crate) async fn stop_poller(host: &Arc<GithubHost>) {
        let polling = host
            .poller
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(polling) = polling {
            let _ = polling.stop.send(true);
            let _ = polling.task.await;
        }
    }

    impl GithubHost {
        fn intake_config(&self, thread: &str) -> Option<RunConfig> {
            // A quick look first, so that a send to any other thread observes nothing.
            let read = config::read_github(&self.parts.dir);
            designation::remember(&self.parts.dir, &read);
            let config::GithubRead::Observed(settings) = read else {
                return None;
            };
            if !settings
                .bindings
                .values()
                .any(|binding| binding.enabled && binding.intake_thread.as_deref() == Some(thread))
            {
                return None;
            }
            // A new identity or a returned binding counts only once observed.
            self.observe().ok()?;
            let current = authority::current(&self.parts, Select::Thread(thread))?;
            Some(RunConfig {
                project_root: Some(current.root),
                purpose: RunPurpose::GithubIntake {
                    generation: current.generation,
                },
                category: Some(INTAKE_CATEGORY.into()),
                conversation: true,
                interactive: true,
                keep_alive: true,
                ..Default::default()
            })
        }
    }

    /// The configuration of an intake run for `thread`, when the host of `dir` holds a current
    /// GitHub intake there.
    pub(crate) fn intake_config(dir: &Path, thread: &str) -> Option<RunConfig> {
        hosts_of(dir)
            .into_iter()
            .find_map(|host| host.intake_config(thread))
    }

    /// The settings file of `dir` was just replaced: its hosts observe it at once.
    pub(crate) fn observe_saved(dir: &Path) {
        for host in hosts_of(dir) {
            host.observe_and_report();
            host.wake.notify_one();
        }
    }
}

/// No product build holds a GitHub intake.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) fn intake_config(_dir: &std::path::Path, _thread: &str) -> Option<runtime::RunConfig> {
    None
}

/// No product build has a host that would observe a save.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) fn observe_saved(_dir: &std::path::Path) {}
