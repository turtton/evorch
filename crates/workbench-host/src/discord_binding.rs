//! Resolving the user's Discord bindings against what the host knows (ADR 0047 §1, D-09).
//!
//! A binding in the user's configuration is only a claim. It becomes a
//! [`ResolvedBinding`] when the registered project whose canonical root it names exists
//! and the stored intake thread belongs to that project as a plain, dedicated root
//! conversation. A display name, a `ProjectId` or a path the caller supplies is never
//! the proof, and a missing record is never replaced by the caller's word.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::{ConnectionGeneration, DiscordBinding, DiscordConfig, PolicyVersion};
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

fn canonical(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

/// Match one binding with the registered projects, the sidebar's threads and the stored
/// thread row. Only an enabled binding resolves.
///
/// # Errors
/// [`BindingRejection`] naming the first missing or mismatched fact.
pub fn resolve_binding(
    name: &str,
    binding: &DiscordBinding,
    projects: &[ProjectRecord],
    threads: &[ThreadRecord],
    stored_thread: impl FnOnce(&str) -> Option<ThreadRow>,
) -> Result<ResolvedBinding, BindingRejection> {
    if !binding.enabled {
        return Err(BindingRejection::Disabled);
    }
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
    Ok(ResolvedBinding {
        name: name.to_owned(),
        project: project.id.clone(),
        root,
        thread: binding.intake_thread.clone(),
        generation: binding.generation(),
        policy: binding.policy_version(),
    })
}

/// Resolve every binding. A binding that does not resolve is simply absent: it never
/// blocks another one, and it is reported with its reason.
pub fn resolve_all(
    discord: &DiscordConfig,
    projects: &[ProjectRecord],
    threads: &[ThreadRecord],
    stored_thread: impl Fn(&str) -> Option<ThreadRow>,
) -> Vec<(String, Result<ResolvedBinding, BindingRejection>)> {
    discord
        .bindings
        .iter()
        .map(|(name, binding)| {
            (
                name.clone(),
                resolve_binding(name, binding, projects, threads, &stored_thread),
            )
        })
        .collect()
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
        let Some(root) = canonical(claim.project_root) else {
            return false;
        };
        (self.resolve)().iter().any(|binding| {
            binding.root == root
                && binding.generation == claim.generation
                && claim.thread.is_none_or(|thread| binding.thread == thread)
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

    fn resolve(
        f: &Fixture,
        projects: &[ProjectRecord],
        threads: &[ThreadRecord],
        stored: Option<ThreadRow>,
    ) -> Result<ResolvedBinding, BindingRejection> {
        resolve_binding("main", &f.binding, projects, threads, |_| stored)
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
        assert_eq!(resolved.generation, f.binding.generation());
        assert_eq!(resolved.policy, f.binding.policy_version());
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
        let resolved = resolve_all(
            &config,
            &[f.project.clone(), f.other_project.clone()],
            &[record(&f.project)],
            |_| Some(row(&f.root)),
        );
        assert_eq!(resolved[0].1, Err(BindingRejection::Disabled));
        assert!(resolved[1].1.is_ok());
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
        assert!(authority.is_current(claim(None, resolved.generation)));
        assert!(authority.is_current(claim(Some("thread-intake"), resolved.generation)));
        assert!(!authority.is_current(claim(Some("thread-other"), resolved.generation)));
        let mut moved = f.binding.clone();
        moved.channel_id = id("999");
        assert!(!authority.is_current(claim(None, moved.generation())));
        assert!(!authority.is_current(IntakeClaim {
            project_root: &f.other_root,
            thread: None,
            generation: resolved.generation,
        }));
        current.lock().unwrap().clear();
        assert!(!authority.is_current(claim(None, resolved.generation)));
    }
}
