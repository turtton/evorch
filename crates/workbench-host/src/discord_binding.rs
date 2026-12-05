//! Resolving the user's Discord bindings against what the host knows (ADR 0047 §1, D-09).
//!
//! A binding in the user's configuration is only a claim. It becomes a
//! [`ResolvedBinding`] when the registered project whose canonical root it names exists
//! and the stored intake thread belongs to that project as a plain, dedicated root
//! conversation. A display name, a `ProjectId` or a path the caller supplies is never
//! the proof, and a missing record is never replaced by the caller's word.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::{
    ConnectionGeneration, DiscordBinding, DiscordConfig, DiscordEpochLedger, DiscordEpochs,
    PolicyVersion,
};
use runtime::discord_intake::{DiscordIntakeAuthority, IntakeClaim};
use storage::threads::ThreadRow;
use workspace_state::{ProjectId, ProjectRecord, ThreadChatRole, ThreadRecord};

/// Why a binding does not resolve. Deliberately coarse and free of secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingRejection {
    Disabled,
    RootUnavailable,
    ProjectNotRegistered,
    ThreadNotFound,
    ThreadOfAnotherProject,
    ThreadNotDedicated,
    ThreadHasWorkHistory,
    EpochNotRecorded,
    ProjectAlreadyBound,
}

/// A binding the host has matched to a registered project and its intake thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBinding {
    pub name: String,
    pub project: ProjectId,
    pub root: PathBuf,
    pub thread: String,
    pub generation: ConnectionGeneration,
    pub policy: PolicyVersion,
}

pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Match one binding with the registered projects, the sidebar's threads and the stored
/// thread row. Only an enabled binding resolves.
///
/// `epochs` is what the ledger issues for the binding's present content; without it the
/// binding does not resolve. `intake_run` says whether a run saved in the thread was
/// itself an intake run: a thread that holds any other run is a work thread, never an
/// intake, so a new intake needs a thread with no history and a resumed one a history
/// that is all intake.
///
/// # Errors
/// [`BindingRejection`] naming the first missing or mismatched fact.
pub fn resolve_binding(
    name: &str,
    binding: &DiscordBinding,
    epochs: Option<DiscordEpochs>,
    projects: &[ProjectRecord],
    threads: &[ThreadRecord],
    stored_thread: impl FnOnce(&str) -> Option<ThreadRow>,
    intake_run: impl Fn(&str) -> bool,
) -> Result<ResolvedBinding, BindingRejection> {
    if !binding.enabled {
        return Err(BindingRejection::Disabled);
    }
    let epochs = epochs.ok_or(BindingRejection::EpochNotRecorded)?;
    let root = canonical(&binding.project_root).ok_or(BindingRejection::RootUnavailable)?;
    let project = projects
        .iter()
        .find(|project| canonical(&project.repo_root).is_some_and(|candidate| candidate == root))
        .ok_or(BindingRejection::ProjectNotRegistered)?;
    let record = threads
        .iter()
        .find(|thread| thread.id.to_string() == binding.intake_thread)
        .ok_or(BindingRejection::ThreadNotFound)?;
    // Without a stored row the thread's project would rest on the sidebar alone.
    let row = stored_thread(&binding.intake_thread).ok_or(BindingRejection::ThreadNotFound)?;
    if record.project_id != project.id
        || row
            .project_root
            .as_deref()
            .and_then(|stored| canonical(Path::new(stored)))
            != Some(root.clone())
    {
        return Err(BindingRejection::ThreadOfAnotherProject);
    }
    let dedicated = record.setup.is_none()
        && record.parent_thread_id.is_none()
        && record.escalation_source_run_id.is_none()
        && record.lineage.is_none()
        && record.lane.is_none()
        && !record.superseded
        && !record.archived
        && matches!(record.chat_role, None | Some(ThreadChatRole::Orchestrator))
        && row.parent_thread_id.is_none()
        && row.lineage_kind.is_none()
        && row.escalation_source_run_id.is_none()
        && !row.superseded
        && !row.archived
        && matches!(row.chat_role.as_deref(), None | Some("Orchestrator"));
    if !dedicated {
        return Err(BindingRejection::ThreadNotDedicated);
    }
    let history = record
        .run_ids
        .iter()
        .map(String::as_str)
        .chain(record.root_run_id.as_deref())
        .chain(row.root_run_id.as_deref());
    if !history.into_iter().all(intake_run) {
        return Err(BindingRejection::ThreadHasWorkHistory);
    }
    Ok(ResolvedBinding {
        name: name.to_owned(),
        project: project.id.clone(),
        root,
        thread: binding.intake_thread.clone(),
        generation: epochs.generation,
        policy: epochs.policy,
    })
}

/// Resolve every binding. A binding that does not resolve is simply absent: it never
/// blocks another one, and it is reported with its reason.
///
/// One project has one binding. The configuration can only compare roots as written, so
/// two bindings that reach the same canonical root through different spellings are both
/// refused here rather than one being chosen.
pub fn resolve_all(
    discord: &DiscordConfig,
    ledger: &DiscordEpochLedger,
    projects: &[ProjectRecord],
    threads: &[ThreadRecord],
    stored_thread: impl Fn(&str) -> Option<ThreadRow>,
    intake_run: impl Fn(&str) -> bool,
) -> Vec<(String, Result<ResolvedBinding, BindingRejection>)> {
    let mut resolved: Vec<_> = discord
        .bindings
        .iter()
        .map(|(name, binding)| {
            (
                name.clone(),
                resolve_binding(
                    name,
                    binding,
                    ledger.epochs(binding),
                    projects,
                    threads,
                    &stored_thread,
                    &intake_run,
                ),
            )
        })
        .collect();
    let roots: Vec<Option<PathBuf>> = resolved
        .iter()
        .map(|(_, result)| result.as_ref().ok().map(|binding| binding.root.clone()))
        .collect();
    for (index, (_, result)) in resolved.iter_mut().enumerate() {
        if roots[index].is_some()
            && roots
                .iter()
                .enumerate()
                .any(|(other, root)| other != index && *root == roots[index])
        {
            *result = Err(BindingRejection::ProjectAlreadyBound);
        }
    }
    resolved
}

/// The runtime's authority question answered from a fresh resolution each time, so a
/// moved, deleted, disabled or re-assigned binding stops being current at once.
pub struct BindingAuthority<F> {
    resolve: F,
}

impl<F> BindingAuthority<F>
where
    F: Fn() -> Vec<ResolvedBinding> + Send + Sync + 'static,
{
    pub fn new(resolve: F) -> Arc<Self> {
        Arc::new(Self { resolve })
    }
}

impl<F> DiscordIntakeAuthority for BindingAuthority<F>
where
    F: Fn() -> Vec<ResolvedBinding> + Send + Sync + 'static,
{
    fn is_current(&self, claim: IntakeClaim<'_>) -> bool {
        self.current(claim).is_some()
    }

    fn current_policy(&self, claim: IntakeClaim<'_>) -> Option<PolicyVersion> {
        self.current(claim).map(|binding| binding.policy)
    }
}

impl<F> BindingAuthority<F>
where
    F: Fn() -> Vec<ResolvedBinding> + Send + Sync + 'static,
{
    fn current(&self, claim: IntakeClaim<'_>) -> Option<ResolvedBinding> {
        let root = canonical(claim.project_root)?;
        (self.resolve)().into_iter().find(|binding| {
            binding.root == root
                && binding.generation == claim.generation
                && binding.thread == claim.thread
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use config::{DiscordCredentialKind, DiscordCredentialRef, DiscordId};
    use storage::threads::{ThreadLineageKind, ThreadSource};
    use workspace_state::ThreadId;

    use super::*;

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        other_root: PathBuf,
        project: ProjectRecord,
        other_project: ProjectRecord,
        binding: DiscordBinding,
    }

    fn id(text: &str) -> DiscordId {
        DiscordId::try_from(text).unwrap()
    }

    fn project(id: &str, root: &Path) -> ProjectRecord {
        ProjectRecord {
            id: ProjectId::new(id),
            name: format!("name-{id}"),
            repo_root: root.to_path_buf(),
            allowed_directories: vec![],
            trust: Default::default(),
            next_thread_sandbox_review: None,
        }
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project").canonicalize_or_create();
        let other_root = dir.path().join("other").canonicalize_or_create();
        Fixture {
            project: project("p1", &root),
            other_project: project("p2", &other_root),
            binding: DiscordBinding {
                enabled: true,
                project_root: root.clone(),
                guild_id: id("100"),
                channel_id: id("200"),
                bot_user_id: id("300"),
                intake_thread: "thread-intake".into(),
                credential: DiscordCredentialRef {
                    kind: DiscordCredentialKind::Keyring,
                    service: "evorch".into(),
                    account: "discord".into(),
                },
                content_disclosure_confirmed: true,
                auto_reply: false,
                users: BTreeMap::new(),
                roles: BTreeMap::new(),
            },
            root,
            other_root,
            _dir: dir,
        }
    }

    trait CanonicalOrCreate {
        fn canonicalize_or_create(self) -> PathBuf;
    }

    impl CanonicalOrCreate for PathBuf {
        fn canonicalize_or_create(self) -> PathBuf {
            std::fs::create_dir_all(&self).unwrap();
            self.canonicalize().unwrap()
        }
    }

    fn record(project: &ProjectRecord) -> ThreadRecord {
        ThreadRecord::new(ThreadId::new("thread-intake"), project.id.clone(), "Intake")
    }

    fn row(root: &Path) -> ThreadRow {
        ThreadRow {
            thread_id: "thread-intake".into(),
            project_id: None,
            project_root: Some(root.to_string_lossy().into_owned()),
            title: None,
            root_run_id: None,
            chat_role: Some("Orchestrator".into()),
            parent_thread_id: None,
            lineage_kind: None,
            fork_point_run_id: None,
            fork_point_context_len: None,
            escalation_source_run_id: None,
            archived: false,
            superseded: false,
            archived_at_ns: None,
            pinned: false,
            archive_revision: None,
            pin_revision: None,
            created_at_ns: 0,
            updated_at_ns: 0,
            source: ThreadSource::Host,
        }
    }

    fn ledger_for(binding: &DiscordBinding) -> DiscordEpochLedger {
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), binding.clone());
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config);
        ledger
    }

    fn resolve_with(
        f: &Fixture,
        projects: &[ProjectRecord],
        threads: &[ThreadRecord],
        stored: Option<ThreadRow>,
        intake_run: impl Fn(&str) -> bool,
    ) -> Result<ResolvedBinding, BindingRejection> {
        resolve_binding(
            "main",
            &f.binding,
            ledger_for(&f.binding).epochs(&f.binding),
            projects,
            threads,
            |_| stored,
            intake_run,
        )
    }

    fn resolve(
        f: &Fixture,
        projects: &[ProjectRecord],
        threads: &[ThreadRecord],
        stored: Option<ThreadRow>,
    ) -> Result<ResolvedBinding, BindingRejection> {
        resolve_with(f, projects, threads, stored, |_| false)
    }

    #[test]
    fn a_registered_project_and_a_dedicated_thread_resolve() {
        let f = fixture();
        let resolved = resolve(
            &f,
            &[f.other_project.clone(), f.project.clone()],
            &[record(&f.project)],
            Some(row(&f.root)),
        )
        .unwrap();
        assert_eq!(resolved.project, f.project.id);
        assert_eq!(resolved.root, f.root);
        let issued = ledger_for(&f.binding).epochs(&f.binding).unwrap();
        assert_eq!(resolved.generation, issued.generation);
        assert_eq!(resolved.policy, issued.policy);
    }

    #[test]
    fn the_root_is_matched_canonically_not_by_name_or_spelling() {
        let mut f = fixture();
        let link = f.root.parent().unwrap().join("alias");
        std::os::unix::fs::symlink(&f.root, &link).unwrap();
        f.binding.project_root = link;
        assert!(
            resolve(
                &f,
                std::slice::from_ref(&f.project),
                &[record(&f.project)],
                Some(row(&f.root))
            )
            .is_ok()
        );
        // The same name under another root is not the project.
        let mut renamed = f.other_project.clone();
        renamed.name = f.project.name.clone();
        assert_eq!(
            resolve(&f, &[renamed], &[record(&f.project)], Some(row(&f.root))),
            Err(BindingRejection::ProjectNotRegistered)
        );
        f.binding.project_root = f.root.join("missing");
        assert_eq!(
            resolve(
                &f,
                std::slice::from_ref(&f.project),
                &[record(&f.project)],
                Some(row(&f.root))
            ),
            Err(BindingRejection::RootUnavailable)
        );
    }

    #[test]
    fn a_thread_must_exist_in_both_records_and_belong_to_the_project() {
        let f = fixture();
        let projects = [f.project.clone(), f.other_project.clone()];
        assert_eq!(
            resolve(&f, &projects, &[], Some(row(&f.root))),
            Err(BindingRejection::ThreadNotFound)
        );
        // No stored row: the caller's word is not a substitute.
        assert_eq!(
            resolve(&f, &projects, &[record(&f.project)], None),
            Err(BindingRejection::ThreadNotFound)
        );
        assert_eq!(
            resolve(
                &f,
                &projects,
                &[record(&f.other_project)],
                Some(row(&f.root))
            ),
            Err(BindingRejection::ThreadOfAnotherProject)
        );
        assert_eq!(
            resolve(
                &f,
                &projects,
                &[record(&f.project)],
                Some(row(&f.other_root))
            ),
            Err(BindingRejection::ThreadOfAnotherProject)
        );
        let mut unknown_root = row(&f.root);
        unknown_root.project_root = None;
        assert_eq!(
            resolve(&f, &projects, &[record(&f.project)], Some(unknown_root)),
            Err(BindingRejection::ThreadOfAnotherProject)
        );
    }

    #[test]
    fn only_a_plain_dedicated_root_conversation_can_be_the_intake() {
        let f = fixture();
        let projects = [f.project.clone()];
        let rejects = |edit_record: fn(&mut ThreadRecord), edit_row: fn(&mut ThreadRow)| {
            let mut thread = record(&f.project);
            let mut stored = row(&f.root);
            edit_record(&mut thread);
            edit_row(&mut stored);
            resolve(&f, &projects, &[thread], Some(stored))
                == Err(BindingRejection::ThreadNotDedicated)
        };
        assert!(rejects(
            |t| t.parent_thread_id = Some(ThreadId::new("parent")),
            |_| {}
        ));
        assert!(rejects(
            |t| t.escalation_source_run_id = Some("run-1".into()),
            |_| {}
        ));
        assert!(rejects(|t| t.superseded = true, |_| {}));
        assert!(rejects(
            |t| t.chat_role = Some(ThreadChatRole::Worker),
            |_| {}
        ));
        assert!(rejects(
            |_| {},
            |r| r.parent_thread_id = Some("parent".into())
        ));
        assert!(rejects(
            |_| {},
            |r| r.lineage_kind = Some(ThreadLineageKind::Fork)
        ));
        assert!(rejects(
            |_| {},
            |r| r.lineage_kind = Some(ThreadLineageKind::Lane)
        ));
        assert!(rejects(|_| {}, |r| r.archived = true));
        assert!(rejects(|_| {}, |r| r.chat_role = Some("Worker".into())));
        assert!(!rejects(|_| {}, |_| {}));
    }

    #[test]
    fn a_thread_with_work_history_is_never_an_intake_but_an_intake_history_resumes() {
        let f = fixture();
        let projects = [f.project.clone()];
        let with_runs = |record_runs: &[&str], root: Option<&str>, stored_root: Option<&str>| {
            let mut thread = record(&f.project);
            thread.run_ids = record_runs.iter().map(|run| (*run).to_owned()).collect();
            thread.root_run_id = root.map(str::to_owned);
            let mut stored = row(&f.root);
            stored.root_run_id = stored_root.map(str::to_owned);
            (thread, stored)
        };
        let only_intake = |run: &str| run == "run-intake";

        // A new intake: a stored thread that has no history at all.
        let (empty, stored) = with_runs(&[], None, None);
        assert!(
            resolve_with(&f, &projects, &[empty], Some(stored), only_intake).is_ok(),
            "an empty thread"
        );
        // A resume: every saved run is an intake run.
        let (resumed, stored) = with_runs(&["run-intake"], Some("run-intake"), Some("run-intake"));
        assert!(resolve_with(&f, &projects, &[resumed], Some(stored), only_intake).is_ok());
        // Any ordinary run, wherever it is recorded, makes it a work thread.
        for (record_runs, root, stored_root) in [
            (vec!["run-work"], None, None),
            (vec!["run-intake", "run-work"], Some("run-intake"), None),
            (vec![], Some("run-work"), None),
            (vec![], None, Some("run-work")),
        ] {
            let (thread, stored) = with_runs(&record_runs, root, stored_root);
            assert_eq!(
                resolve_with(&f, &projects, &[thread], Some(stored), only_intake),
                Err(BindingRejection::ThreadHasWorkHistory),
                "{record_runs:?} {root:?} {stored_root:?}"
            );
        }
    }

    #[test]
    fn a_binding_the_ledger_has_not_seen_does_not_resolve() {
        let f = fixture();
        let resolved = resolve_binding(
            "main",
            &f.binding,
            None,
            std::slice::from_ref(&f.project),
            &[record(&f.project)],
            |_| Some(row(&f.root)),
            |_| false,
        );
        assert_eq!(resolved, Err(BindingRejection::EpochNotRecorded));
    }

    #[test]
    fn a_disabled_binding_resolves_to_nothing_and_never_blocks_another() {
        let f = fixture();
        let mut config = DiscordConfig::default();
        let mut disabled = f.binding.clone();
        disabled.enabled = false;
        disabled.channel_id = id("201");
        disabled.intake_thread = "thread-disabled".into();
        disabled.project_root = f.other_root.clone();
        config.bindings.insert("a_disabled".into(), disabled);
        config.bindings.insert("b_main".into(), f.binding.clone());
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config);
        let resolved = resolve_all(
            &config,
            &ledger,
            &[f.project.clone(), f.other_project.clone()],
            &[record(&f.project)],
            |_| Some(row(&f.root)),
            |_| false,
        );
        assert_eq!(resolved[0].1, Err(BindingRejection::Disabled));
        assert!(resolved[1].1.is_ok());
    }

    #[test]
    fn two_bindings_reaching_one_canonical_root_are_both_refused() {
        let f = fixture();
        let link = f.root.parent().unwrap().join("alias");
        std::os::unix::fs::symlink(&f.root, &link).unwrap();
        let mut second = f.binding.clone();
        second.project_root = link;
        second.channel_id = id("201");
        second.intake_thread = "thread-second".into();
        let mut config = DiscordConfig::default();
        config.bindings.insert("a_main".into(), f.binding.clone());
        config.bindings.insert("b_alias".into(), second.clone());
        config
            .validate()
            .expect("the spellings differ, so config accepts them");
        let mut ledger = DiscordEpochLedger::default();
        ledger.observe(&config);
        let mut other_thread = record(&f.project);
        other_thread.id = ThreadId::new("thread-second");
        let resolved = resolve_all(
            &config,
            &ledger,
            std::slice::from_ref(&f.project),
            &[record(&f.project), other_thread],
            |thread| {
                let mut stored = row(&f.root);
                stored.thread_id = thread.to_owned();
                Some(stored)
            },
            |_| false,
        );
        assert!(
            resolved
                .iter()
                .all(|(_, result)| *result == Err(BindingRejection::ProjectAlreadyBound)),
            "{resolved:?}"
        );
    }

    #[test]
    fn authority_follows_the_current_resolution_not_a_remembered_one() {
        let f = fixture();
        let resolved = resolve(
            &f,
            std::slice::from_ref(&f.project),
            &[record(&f.project)],
            Some(row(&f.root)),
        )
        .unwrap();
        let current = Arc::new(std::sync::Mutex::new(vec![resolved.clone()]));
        let authority = {
            let current = Arc::clone(&current);
            BindingAuthority::new(move || current.lock().unwrap().clone())
        };
        let claim = |thread, generation| IntakeClaim {
            project_root: &f.root,
            thread,
            generation,
        };
        assert!(authority.is_current(claim("thread-intake", resolved.generation)));
        // The destination thread is mandatory and must be the binding's own.
        assert!(!authority.is_current(claim("thread-other", resolved.generation)));
        assert!(!authority.is_current(claim("", resolved.generation)));
        // Another connection generation is another connection.
        let mut ledger = ledger_for(&f.binding);
        let mut moved = f.binding.clone();
        moved.channel_id = id("999");
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), moved.clone());
        ledger.observe(&config);
        let moved_generation = ledger.epochs(&moved).unwrap().generation;
        assert!(!authority.is_current(claim("thread-intake", moved_generation)));
        assert!(!authority.is_current(IntakeClaim {
            project_root: &f.other_root,
            thread: "thread-intake",
            generation: resolved.generation,
        }));
        current.lock().unwrap().clear();
        assert!(!authority.is_current(claim("thread-intake", resolved.generation)));
    }

    #[test]
    fn a_generation_issued_before_the_destination_moved_and_came_back_is_not_current() {
        let f = fixture();
        let projects = [f.project.clone()];
        let mut ledger = ledger_for(&f.binding);
        let before = ledger.epochs(&f.binding).unwrap();
        let mut elsewhere = f.binding.clone();
        elsewhere.intake_thread = "thread-other".into();
        let mut config = DiscordConfig::default();
        config.bindings.insert("main".into(), elsewhere);
        ledger.observe(&config);
        config.bindings.insert("main".into(), f.binding.clone());
        ledger.observe(&config);
        let after = resolve_binding(
            "main",
            &f.binding,
            ledger.epochs(&f.binding),
            &projects,
            &[record(&f.project)],
            |_| Some(row(&f.root)),
            |_| false,
        )
        .unwrap();
        assert_ne!(after.generation, before.generation);
        let authority = BindingAuthority::new({
            let after = after.clone();
            move || vec![after.clone()]
        });
        assert!(!authority.is_current(IntakeClaim {
            project_root: &f.root,
            thread: "thread-intake",
            generation: before.generation,
        }));
        assert!(authority.is_current(IntakeClaim {
            project_root: &f.root,
            thread: "thread-intake",
            generation: after.generation,
        }));
    }
}
