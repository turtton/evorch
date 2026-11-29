//! What the lane delivery host reads from the command service (ADR 0044 Phase 1c).
//!
//! The runtime's lane delivery asks a host only who a thread currently is: its root run and the
//! authority a finished root may be restored under. The service republishes a snapshot of its
//! bindings after every change ([`BindingTable`]) because the delivery host runs on the
//! runtime's executor, not on the thread that owns the service.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use runtime::{RunConfig, RunId};

/// What the command sink knows of a thread's conversation, copied for the host.
#[derive(Clone, PartialEq, Eq)]
pub struct ThreadBinding {
    pub root: RunId,
    pub project_root: Option<PathBuf>,
    pub goal_project: Option<String>,
}

/// The sink's bindings as of its last change, shared with the host.
#[derive(Clone, Default)]
pub struct BindingTable(
    Arc<Mutex<PublishedBindings>>,
    Arc<std::sync::atomic::AtomicU64>,
);
#[derive(Default, PartialEq, Eq)]
struct PublishedBindings {
    resolved: BTreeMap<String, ThreadBinding>,
    chats: BTreeMap<String, RunId>,
    goals: BTreeMap<String, RunId>,
    projects: BTreeMap<String, String>,
}
/// Opaque non-authority observation. Commit checks it without the host mutex.
#[derive(Clone)]
pub struct BindingObservation {
    generation: Arc<std::sync::atomic::AtomicU64>,
    expected: u64,
    bindings: Arc<Mutex<PublishedBindings>>,
}
impl BindingObservation {
    /// Hold the publication exclusion through a memory-only admission boundary.
    pub fn with_current<T>(&self, transition: impl FnOnce() -> T) -> Option<T> {
        let _guard = self.bindings.lock().ok()?;
        self.is_current().then(transition)
    }
    pub fn same_revision(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.generation, &other.generation)
            && self.expected == other.expected
            && self.is_current()
    }
    pub fn is_current(&self) -> bool {
        self.expected != u64::MAX
            && self.generation.load(std::sync::atomic::Ordering::Acquire) == self.expected
    }
}

impl BindingTable {
    pub fn observe(&self) -> BindingObservation {
        BindingObservation {
            generation: self.1.clone(),
            bindings: self.0.clone(),
            expected: self.1.load(std::sync::atomic::Ordering::Acquire),
        }
    }
    pub fn replace(&self, resolved: BTreeMap<String, ThreadBinding>) {
        self.publish(PublishedBindings {
            resolved,
            ..Default::default()
        });
    }

    pub(crate) fn publish_roles(
        &self,
        resolved: BTreeMap<String, ThreadBinding>,
        chats: &BTreeMap<String, RunId>,
        goals: &BTreeMap<String, RunId>,
        projects: &BTreeMap<String, String>,
    ) {
        self.publish(PublishedBindings {
            resolved,
            chats: chats.clone(),
            goals: goals.clone(),
            projects: projects.clone(),
        });
    }

    fn publish(&self, bindings: PublishedBindings) {
        let mut current = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *current == bindings {
            return;
        }
        // Invalidate BEFORE publishing. Exhaustion is permanently unavailable;
        // never wrap or reuse a binding observation after A -> B -> A.
        let _ = self.1.try_update(
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
            |v| v.checked_add(1),
        );
        *current = bindings;
    }

    pub fn get(&self, thread: &str) -> Option<ThreadBinding> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolved
            .get(thread)
            .cloned()
    }
}

/// Reads the lessons the new run starts from; a failure only drops them.
pub fn memory_boundary(
    runtime: &runtime::AgentRuntime,
    config: Option<&storage::StorageConfig>,
    root: Option<&Path>,
) -> Option<runtime::memory::MemoryBoundary> {
    let config = config?;
    let root = root?;
    let project = runtime.project_slug(root).unwrap_or_else(|| {
        runtime::repository::derive_repo_slug_owned(root, runtime.spawn_ledger())
    });
    runtime::memory::MemoryBoundary::capture(config, &project)
        .inspect_err(|error| tracing::warn!(%error, %project, "memory read failed"))
        .ok()
}

/// What renewing a restored team coordinator's current capability reads.
pub struct TeamSource<'a> {
    pub runtime: &'a runtime::AgentRuntime,
    pub memory_config: Option<&'a storage::StorageConfig>,
    pub team_writer: Option<&'a storage::StorageHandle>,
    pub goal_project: Option<&'a str>,
}

impl TeamSource<'_> {
    /// Renews the current team capability of a restored team coordinator. It is not a model
    /// message.
    pub fn renew(
        &self,
        thread: &str,
        run: RunId,
        prompt: Option<&str>,
        authority: &mut RunConfig,
    ) -> Result<(), String> {
        if !self
            .runtime
            .restore_diagnostics(run)
            .ok()
            .flatten()
            .is_some_and(|diagnostics| diagnostics.renewable_team.is_some())
        {
            return Ok(());
        }
        let project = self
            .goal_project
            .ok_or("Current project binding is required to continue this team")?;
        let (Some(config), Some(writer)) = (self.memory_config, self.team_writer) else {
            return Err("Current team storage is unavailable".into());
        };
        authority.team_store = Some(runtime::team_context::TeamStore {
            config: config.clone(),
            writer: writer.clone(),
            id: format!("{project}:{thread}"),
        });
        authority.topology = runtime::CoordinationTopology::DynamicTeam { max_workers: 3 };
        authority.delegation_value = Some(
            prompt
                .unwrap_or("Resume the existing team coordination")
                .into(),
        );
        authority.finding_store = Some(config.db_path.clone());
        Ok(())
    }
}

/// Resolve persisted thread identity against the current host's project directory.
/// Neither a client path nor a saved execution recipe may replace its binding.
/// Project trust restricts runtime capabilities; it does not prohibit conversation.
pub(crate) fn current_thread_project(
    runtime: &runtime::AgentRuntime,
    sidebar: Option<&Path>,
    thread: &str,
    requested: Option<&Path>,
) -> Result<Option<PathBuf>, workbench_protocol::errors::WorkbenchError> {
    use workbench_protocol::errors::{ErrorCode, RetryAdvice, WorkbenchError};
    let fail =
        |code, message: &str| WorkbenchError::new(code, message, RetryAdvice::UserActionRequired);
    let stored = runtime
        .with_storage_reader(|db| {
            if db.tombstones()?.contains_thread(thread) {
                return Ok((true, None));
            }
            Ok((false, db.thread(thread)?))
        })
        .map_err(|_| {
            fail(
                ErrorCode::StorageUnavailable,
                "thread binding is unavailable",
            )
        })?;
    let Some((deleted, stored)) = stored else {
        return Ok(requested.map(Path::to_path_buf));
    };
    if deleted {
        return Err(fail(ErrorCode::NotFound, "conversation was deleted"));
    }
    let requested = requested
        .map(std::fs::canonicalize)
        .transpose()
        .map_err(|_| fail(ErrorCode::NotFound, "project root is unavailable"))?;
    let Some(stored) = stored else {
        return Ok(requested);
    };
    let root = stored
        .project_root
        .as_ref()
        .map(std::fs::canonicalize)
        .transpose()
        .map_err(|_| fail(ErrorCode::NotFound, "stored project root is unavailable"))?
        .ok_or_else(|| {
            fail(
                ErrorCode::Conflict,
                "conversation has no current project binding",
            )
        })?;
    if requested
        .as_ref()
        .is_some_and(|requested| requested != &root)
    {
        return Err(fail(
            ErrorCode::PermissionDenied,
            "conversation belongs to another project",
        ));
    }
    if let Some(sidebar) = sidebar {
        let document = workspace_state::SidebarStore::new(sidebar)
            .read_unlocked()
            .map_err(|_| {
                fail(
                    ErrorCode::PermissionDenied,
                    "host project trust is unavailable",
                )
            })?;
        let project = document
            .sidebar
            .projects
            .iter()
            .find(|project| {
                std::fs::canonicalize(&project.repo_root).is_ok_and(|candidate| candidate == root)
            })
            .ok_or_else(|| {
                fail(
                    ErrorCode::PermissionDenied,
                    "project is not registered with this core",
                )
            })?;
        if document
            .sidebar
            .threads
            .iter()
            .find(|record| record.id.to_string() == thread)
            .is_some_and(|record| record.project_id != project.id)
        {
            return Err(fail(
                ErrorCode::PermissionDenied,
                "conversation project binding changed",
            ));
        }
    }
    Ok(Some(root))
}

/// Whether a thread belongs to a lane: it is in the lane ledger, or its lineage says so. The
/// projection's lane mark and the refusal of a branch from a lane's thread both read this, so
/// a thread the client is told is not a lane is never one the core refuses for being one.
pub(crate) fn belongs_to_lane(
    in_ledger: bool,
    lineage: Option<storage::threads::ThreadLineageKind>,
) -> bool {
    in_ledger || lineage == Some(storage::threads::ThreadLineageKind::Lane)
}

#[cfg(test)]
mod binding_observation_tests {
    use super::*;
    #[test]
    fn identical_publication_preserves_proof_but_aba_and_exhaustion_do_not() {
        let table = BindingTable::default();
        let proof = table.observe();
        assert!(proof.is_current());
        table.replace(Default::default());
        assert!(proof.is_current());
        let binding = || {
            BTreeMap::from([(
                "thread".into(),
                ThreadBinding {
                    root: RunId::new(1),
                    project_root: None,
                    goal_project: None,
                },
            )])
        };
        table.replace(binding());
        table.replace(Default::default());
        assert!(!proof.is_current());
        assert!(table.observe().is_current());
        table
            .1
            .store(u64::MAX - 1, std::sync::atomic::Ordering::Release);
        let last = table.observe();
        table.replace(binding());
        assert!(!last.is_current());
        assert!(!table.observe().is_current());
        table.replace(Default::default());
        assert!(!table.observe().is_current());
    }
}
