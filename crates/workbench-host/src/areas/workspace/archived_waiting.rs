use super::*;
use crate::commands::RootRecoveryGuard;
use crate::lane::ThreadBinding;
use std::sync::Mutex;
use storage::recovery::restart::ArchivedWaitingReceipt;

const RETAINED_BINDING_OBSERVATIONS: usize = 3;

#[derive(Debug)]
pub enum RetainedBindingError {
    Progress,
    Archived,
    AuthorityChanged,
    Storage(String),
}

pub(crate) struct RetainedBinding {
    pub(crate) runtime: AgentRuntime,
    archive: SidebarArchiveReader,
    pub(crate) run: runtime::RunId,
    receipt: ArchivedWaitingReceipt,
    incarnation: String,
}

struct BindingEvidence {
    ledger: storage::ThreadLedgerObservation,
    revision: u64,
}

fn reobserve_binding<T>(
    mut observe: impl FnMut() -> Result<T, RetainedBindingError>,
) -> Result<T, RetainedBindingError> {
    for _ in 0..RETAINED_BINDING_OBSERVATIONS {
        match observe() {
            Err(RetainedBindingError::Progress) => (),
            result => return result,
        }
    }
    Err(RetainedBindingError::Progress)
}

pub struct ArchiveWaitingPublication(Vec<(RetainedBinding, RootRecoveryGuard)>, Revision);

impl WorkspaceArea {
    pub(crate) fn retained_binding(&self, thread: &str) -> Option<RetainedBinding> {
        let runtime = self.inner.as_ref()?.runtime.as_ref()?;
        let (run, receipt, incarnation) = runtime.retained_waiting_endpoint(thread)?;
        Some(RetainedBinding {
            runtime: runtime.clone(),
            archive: self.archive_reader()?,
            run,
            receipt,
            incarnation,
        })
    }
}

impl ArchiveWaitingPublication {
    pub(crate) fn prepare(host: &crate::CommandHost, save: &SavedArchive) -> Option<Self> {
        if save.archived || save.family.membership_epoch != 0 {
            return None;
        }
        let jobs = host
            .service()
            .runtime()
            .retained_waiting_family(save.family.key.as_str())
            .into_iter()
            .filter_map(|(_, receipt)| {
                let target = host
                    .areas
                    .workspace
                    .retained_binding(&receipt.thread.thread_id)?;
                let guard = target.fence(host.service()).ok()?;
                Some((target, guard))
            })
            .collect::<Vec<_>>();
        (!jobs.is_empty()).then_some(Self(jobs, save.revision))
    }

    pub fn run(self, host: &Mutex<crate::CommandHost>) {
        for (target, guard) in self.0 {
            let result = target
                .publish_with_retry(host, Some(&guard), Some(self.1.0))
                .and_then(|revision| {
                    target.deliver::<RetainedBindingError>(
                        host,
                        &guard,
                        Some(revision),
                        None,
                        |_| Ok((runtime::RunConfig::default(), None)),
                    )
                });
            if let Err(reason) = result {
                tracing::warn!(run = %target.run, thread = target.thread(), ?reason, "retained Waiting unarchive deferred");
            }
        }
    }
}

impl RetainedBinding {
    pub(crate) fn thread(&self) -> &str {
        &self.receipt.thread.thread_id
    }

    pub(crate) fn project(&self) -> &Path {
        Path::new(&self.receipt.thread.project_root)
    }

    pub(crate) fn fence(
        &self,
        service: &crate::commands::CommandService,
    ) -> Result<RootRecoveryGuard, RetainedBindingError> {
        self.check_binding(service, None)?;
        service
            .begin_root_recovery(vec![(
                self.thread().into(),
                ThreadBinding {
                    root: self.run,
                    project_root: Some(self.project().into()),
                    goal_project: None,
                },
            )])
            .map_err(|_| RetainedBindingError::Progress)
    }

    fn check_binding(
        &self,
        service: &crate::commands::CommandService,
        guard: Option<&RootRecoveryGuard>,
    ) -> Result<(), RetainedBindingError> {
        let bindings = &service.bindings;
        if guard.is_some_and(RootRecoveryGuard::invalidated)
            || !self
                .runtime
                .retained_endpoint_current(self.run, &self.incarnation)
            || bindings
                .chat_runs
                .iter()
                .any(|(key, id)| key != self.thread() && *id == self.run)
            || bindings.goal_runs.values().any(|id| *id == self.run)
            || bindings.goal_runs.contains_key(self.thread())
            || bindings.goal_projects.contains_key(self.thread())
            || bindings.stopped_by_us.contains(self.thread())
            || bindings
                .chat_runs
                .get(self.thread())
                .is_some_and(|id| *id != self.run)
        {
            return Err(RetainedBindingError::AuthorityChanged);
        }
        if guard.is_none() && service.root_recovery_pending(self.thread()) {
            return Err(RetainedBindingError::Progress);
        }
        Ok(())
    }

    fn lease(&self) -> Result<SidebarArchiveLease, RetainedBindingError> {
        self.archive.try_lock_waiting().map_err(|e| match e {
            StoreError::Busy => RetainedBindingError::Progress,
            e => RetainedBindingError::Storage(e.to_string()),
        })
    }

    fn observe(
        &self,
        _lease: &SidebarArchiveLease,
        expected_revision: Option<u64>,
    ) -> Result<BindingEvidence, RetainedBindingError> {
        use RetainedBindingError::*;
        let ledger = self
            .runtime
            .observe_archived_waiting_ledger()
            .ok_or(Progress)?;
        let db = self
            .runtime
            .open_storage_reader()
            .ok_or_else(|| Storage("archive storage unavailable".into()))?
            .map_err(|e| Storage(e.to_string()))?;
        let states = self.archive.observe(&db).map_err(Storage)?;
        let current = db
            .waiting_thread_identity(self.thread(), &self.receipt.thread.root_run_id)
            .map_err(|e| Storage(e.to_string()))?;
        let intent = db
            .resume_intent(&self.receipt.thread.root_run_id)
            .map_err(|e| Storage(e.to_string()))?;
        if !ledger.is_current() {
            return Err(Progress);
        }
        let (current, archived) = current.ok_or(AuthorityChanged)?;
        if !self.receipt.thread.same_authority_scope(&current)
            || intent.is_none_or(|row| row.incarnation != self.incarnation)
            || !states
                .get(self.thread())
                .is_some_and(|state| state.matches_waiting_thread(&current, archived))
        {
            return Err(AuthorityChanged);
        }
        if expected_revision.is_some_and(|revision| revision != current.archive_revision) {
            return Err(AuthorityChanged);
        }
        if archived {
            return Err(Archived);
        }
        if current.archive_revision <= self.receipt.thread.archive_revision {
            return Err(AuthorityChanged);
        }
        Ok(BindingEvidence {
            ledger,
            revision: current.archive_revision,
        })
    }

    fn publish_once(
        &self,
        host: &Mutex<crate::CommandHost>,
        guard: Option<&RootRecoveryGuard>,
        expected_revision: Option<u64>,
    ) -> Result<u64, RetainedBindingError> {
        let proof = self.observe(&self.lease()?, expected_revision)?;
        // The temporary lease is gone; Workspace saves under host -> sidebar.
        let mut host = host
            .lock()
            .map_err(|_| RetainedBindingError::Storage("command host unavailable".into()))?;
        let service = host.service_mut();
        self.check_binding(service, guard)?;
        if !proof.ledger.is_current() {
            return Err(RetainedBindingError::Progress);
        }
        let thread = self.thread();
        if service.bindings.chat_runs.get(thread) != Some(&self.run) {
            service.bindings.chat_runs.insert(thread.into(), self.run);
            service
                .bindings
                .thread_roots
                .insert(thread.into(), self.project().into());
            service.publish_lane_bindings();
        }
        Ok(proof.revision)
    }

    pub(crate) fn publish_with_retry(
        &self,
        host: &Mutex<crate::CommandHost>,
        guard: Option<&RootRecoveryGuard>,
        revision: Option<u64>,
    ) -> Result<u64, RetainedBindingError> {
        reobserve_binding(|| self.publish_once(host, guard, revision))
    }

    pub(crate) fn deliver<E: From<RetainedBindingError>>(
        &self,
        host: &Mutex<crate::CommandHost>,
        guard: &RootRecoveryGuard,
        revision: Option<u64>,
        attachments: Option<&sandbox::attachments::AttachmentRoot>,
        prepare: impl FnOnce(
            &SidebarArchiveLease,
        ) -> Result<
            (
                runtime::RunConfig,
                Option<(String, runtime::ModelPreferenceUpdate)>,
            ),
            E,
        >,
    ) -> Result<Option<runtime::RunId>, E> {
        let memory = {
            let host = host
                .lock()
                .map_err(|_| RetainedBindingError::Storage("command host unavailable".into()))?;
            self.check_binding(host.service(), Some(guard))?;
            host.service().memory_config().cloned()
        };
        let memory =
            crate::lane::memory_boundary(&self.runtime, memory.as_ref(), Some(self.project()));
        // Match Workspace's attachment -> sidebar order. Never take host while
        // holding either lock, including during result/receipt publication.
        let _attachments = attachments
            .map(|root| root.try_lock_thread(self.thread()))
            .transpose()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    RetainedBindingError::Progress
                } else {
                    RetainedBindingError::Storage(e.to_string())
                }
            })?;
        let lease = self.lease()?;
        if guard.invalidated() {
            return Err(RetainedBindingError::AuthorityChanged.into());
        }
        let proof = self
            .observe(&lease, revision)
            .map_err(|error| match error {
                RetainedBindingError::Archived => RetainedBindingError::AuthorityChanged,
                other => other,
            })?;
        self.runtime.deliver_retained_archived_waiting_prepared(
            self.run,
            self.incarnation.clone(),
            proof.revision,
            || {
                let (config, input) = prepare(&lease)?;
                let config = runtime::RunConfig {
                    project_root: Some(self.project().into()),
                    conversation: true,
                    interactive: true,
                    keep_alive: true,
                    memory: if config.purpose.setup_binding().is_some() {
                        None
                    } else {
                        memory
                    },
                    ..config
                };
                Ok((config, input))
            },
            |error| {
                match error {
                    runtime::RuntimeError::RestartBusy
                    | runtime::RuntimeError::RestartLedgerChanged => RetainedBindingError::Progress,
                    error => RetainedBindingError::Storage(error.to_string()),
                }
                .into()
            },
        )
    }
}

/// A single repair observation for initial restart admission. It must not wake
/// a run, and must not be used by callers that already own a restart proof.
pub fn repair_initial_retained_binding(
    host: &Mutex<crate::CommandHost>,
    thread: &str,
) -> Result<(), RetainedBindingError> {
    let candidate = {
        let host = host
            .lock()
            .map_err(|_| RetainedBindingError::Storage("command host unavailable".into()))?;
        if host.service().root_recovery_pending(thread) {
            return Err(RetainedBindingError::Progress);
        }
        if host.service().bindings.chat_runs.contains_key(thread) {
            return Ok(());
        }
        host.areas
            .workspace
            .retained_binding(thread)
            .map(|candidate| {
                let guard = candidate.fence(host.service())?;
                Ok::<_, RetainedBindingError>((candidate, guard))
            })
            .transpose()?
    };
    if let Some((candidate, guard)) = candidate {
        match candidate.publish_once(host, Some(&guard), None) {
            Ok(_) | Err(RetainedBindingError::Archived) => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_binding_reobserves_until_budget_or_authority_change() {
        use RetainedBindingError::*;
        let dir = tempfile::tempdir().unwrap();
        let storage = storage::Storage::open(storage::StorageConfig {
            db_path: dir.path().join("ledger.db"),
            ..Default::default()
        })
        .unwrap();
        let writer = storage.handle();
        let mut observations = 0;
        let run = reobserve_binding(|| {
            observations += 1;
            let stamp = writer.observe_thread_ledger().ok_or(Progress)?;
            if observations == 1 {
                writer
                    .upsert_threads_host(&[storage::threads::ThreadUpsert {
                        thread_id: "unrelated-family".into(),
                        ..Default::default()
                    }])
                    .unwrap();
            }
            stamp.is_current().then_some("original run").ok_or(Progress)
        });
        assert!(matches!(run, Ok("original run")));
        assert_eq!(observations, 2);

        for (authority_changes, expected) in [(false, 3), (true, 2)] {
            let mut observations = 0;
            let result = reobserve_binding::<()>(|| {
                observations += 1;
                if authority_changes && observations == 2 {
                    Err(AuthorityChanged)
                } else {
                    Err(Progress)
                }
            });
            assert_eq!(observations, expected);
            assert!(matches!(
                (authority_changes, result),
                (true, Err(AuthorityChanged)) | (false, Err(Progress))
            ));
        }
    }
}
