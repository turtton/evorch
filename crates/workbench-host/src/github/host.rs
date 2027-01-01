//! The GitHub intake host. No product build composes one: installing it is a test entry, and a
//! product build's [`intake_config`] and [`observe_saved`] do nothing.

#[cfg(any(test, feature = "test-support"))]
pub(crate) use enabled::*;

#[cfg(test)]
type Hook = Box<dyn FnOnce() + Send>;

/// Pauses inside an observation, to fix the order of two of them.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct ObserveHooks {
    pub(crate) before_lock: std::sync::Mutex<Option<Hook>>,
    pub(crate) after_read: std::sync::Mutex<Option<Hook>>,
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
    #[cfg(test)]
    pub(super) hooks: ObserveHooks,
}

#[cfg(any(test, feature = "test-support"))]
mod enabled {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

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
