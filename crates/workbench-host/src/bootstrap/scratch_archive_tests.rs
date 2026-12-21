//! Archiving a family through the production host collects its scratch: the
//! command hints the worker once the archive is saved, the checker `bootstrap`
//! installed reads the sidebar, and the archive pass renames the
//! directory. Only the model and the per-run sandbox are replaced.

use super::*;
use crate::provenance::local_desktop;
use runtime::{AgentInvocationContext, AgentModel, Role, RuntimeError};
use sha2::{Digest, Sha256};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use workbench_protocol::commands::{Command, CommandResult, ThreadTarget};
use workbench_protocol::ids::{SessionId, ThreadId as WireThread};
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::namespaces::{WorkspaceCommand, WorkspaceQuery, WorkspaceReply};
use workbench_protocol::queries::{PageRequest, Query, QueryReply};
use workspace_state::{
    ProjectId, SidebarDocument, SidebarStore, ThreadId as StateThread, ThreadRecord,
};

struct NoProviderCalls;
#[async_trait::async_trait]
impl AgentModel for NoProviderCalls {
    fn selected_model(&self, _: Role, _: Option<&str>) -> String {
        "local/test".into()
    }
    async fn complete(
        &self,
        _: &AgentInvocationContext,
        _: Role,
        _: &[providers::Message],
        _: &[providers::ToolSpec],
    ) -> Result<providers::ChatResponse, RuntimeError> {
        panic!("archiving must not call a provider");
    }
}

struct Direct;
impl runtime::SandboxFactory for Direct {
    fn build(
        &self,
        _: &runtime::ExecutionPolicy,
        _: &runtime::WorkspaceMounts,
    ) -> Result<Arc<dyn sandbox::Sandbox>, sandbox::SandboxError> {
        Ok(Arc::new(sandbox::DirectSandbox::new_unchecked()))
    }
}

struct World {
    _owners: test_socket_dir::SocketDir,
    owners: PathBuf,
    boot: BootstrappedHost,
    _dir: tempfile::TempDir,
}

async fn world(threads: &[&str]) -> World {
    // These tests pin the archive-time detachment itself: no temporary file grace.
    world_with(threads, 0, None).await
}

async fn world_with(
    threads: &[&str],
    grace_days: u32,
    clock: Option<Arc<dyn Fn() -> i64 + Send + Sync>>,
) -> World {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("config");
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(
        config.join("config.toml"),
        format!(
            "[storage.thread_retention]\narchived_temp_file_delete_after_days = {grace_days}\n"
        ),
    )
    .unwrap();
    let store = SidebarStore::new(config.join("sidebar.json"));
    let mut document = SidebarDocument::default();
    document
        .sidebar
        .add_project(ProjectId::new("p"), "repo", &repo)
        .unwrap();
    for id in threads {
        document.sidebar.threads.push(ThreadRecord::new(
            StateThread::new(*id),
            ProjectId::new("p"),
            *id,
        ));
    }
    document.sidebar.refresh_derived();
    {
        let lock = store.lock().unwrap();
        store.write(&lock, &document).unwrap();
    }
    let owners = test_socket_dir::SocketDir::new();
    let options = BootstrapOptions {
        config_dir: config,
        project_root: repo,
        ownership_root: owners.path().into(),
    };
    let seams = TestSeams {
        model: Arc::new(NoProviderCalls),
        sandbox: Arc::new(Direct),
    };
    let boot = match clock {
        Some(clock) => {
            BootstrappedHost::open_with_archive_clock_for_test(options, seams, clock).await
        }
        None => BootstrappedHost::open_with_test_seams(options, seams).await,
    }
    .unwrap();
    World {
        owners: owners.path().to_path_buf(),
        _owners: owners,
        boot,
        _dir: dir,
    }
}

impl World {
    /// A scratch directory with content under the owner's identity-marked root.
    fn scratch(&self, thread: &str) -> PathBuf {
        let dir = self.boot.scratch.clone().thread_dir(thread);
        let canonical = self.owners.canonicalize().unwrap();
        let digest = format!("{:x}", Sha256::digest(canonical.as_os_str().as_bytes()));
        let name = sandbox::scratch::ScratchRoot::name_of_entry(
            dir.file_name().unwrap().to_str().unwrap(),
        );
        let prepared = sandbox::scratch::ScratchRoot::fixed(&digest[..8], &digest)
            .unwrap()
            .prepare(name)
            .unwrap();
        assert_eq!(prepared, dir);
        std::fs::write(dir.join("keep"), b"scratch").unwrap();
        dir
    }

    fn archive(&self, thread: &str) {
        assert!(matches!(
            self.archive_result(thread),
            WorkspaceResult::Applied(_)
        ));
    }

    fn archive_result(&self, thread: &str) -> WorkspaceResult {
        let wire = WireThread::new(thread).unwrap();
        let mut host = self.boot.host.lock().unwrap();
        let session = SessionId::new("test").unwrap();
        let QueryReply::Workspace(WorkspaceReply::Families(page)) = host
            .handle_query(
                &session,
                &Query::Workspace(WorkspaceQuery::ListFamilies(PageRequest::default())),
                &crate::provenance::local_desktop(),
            )
            .unwrap()
        else {
            panic!("not families")
        };
        let QueryReply::Workspace(WorkspaceReply::ThreadDetail(detail)) = host
            .handle_query(
                &session,
                &Query::Workspace(WorkspaceQuery::GetThreadDetail(ThreadTarget {
                    thread: wire.clone(),
                })),
                &crate::provenance::local_desktop(),
            )
            .unwrap()
        else {
            panic!("not a thread detail")
        };
        let family = page
            .items
            .into_iter()
            .find(|family| Some(&family.key) == detail.family.as_ref())
            .expect("the thread belongs to a family");
        let reply = host
            .handle_command(
                Command::Workspace(WorkspaceCommand::SetFamilyArchived(SetFamilyArchived {
                    thread: wire,
                    archived: true,
                    expected_family: FamilyIdentity {
                        key: family.key.clone(),
                        membership_epoch: family.membership_epoch,
                    },
                    expected_revision: family.archive_revision,
                })),
                local_desktop(),
            )
            .unwrap();
        match *reply.result.unwrap() {
            CommandResult::Workspace(result) => result,
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn archiving_through_the_host_collects_the_scratch() {
    let w = world(&["t", "other"]).await;
    let archived = w.scratch("t");
    let kept = w.scratch("other");
    w.archive("t");
    w.boot.scratch_archive.barrier().recv().unwrap();
    assert!(!archived.exists());
    assert!(kept.join("keep").exists());
}

// Given: a one-day temporary file grace over an injected clock
// When: a family is archived through the host, and the retention owner ticks within the grace
// and at its end / Then: the archive keeps the scratch and attachments until the end, and the
// owner's own scan alone collects both then (no second archive request)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_collects_an_archives_files_only_after_its_grace() {
    const DAY: i64 = 86_400 * 1_000_000_000;
    let real = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let now = Arc::new(std::sync::atomic::AtomicI64::new(
        i64::try_from(real).unwrap(),
    ));
    let mut w = world_with(
        &["t"],
        1,
        Some({
            let now = now.clone();
            Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst))
        }),
    )
    .await;
    let dir = w.scratch("t");
    let files = w
        .boot
        .runtime
        .attachment_root()
        .unwrap()
        .files("t")
        .unwrap();
    std::fs::write(files.path().join("old.txt"), b"attachment").unwrap();
    let files = files.path().to_path_buf();
    w.archive("t");
    let archived = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let archived = i64::try_from(archived).unwrap();
    w.boot.scratch_archive.barrier().recv().unwrap();
    assert!(dir.join("keep").exists() && files.join("old.txt").exists());
    // The manual archive saved the real time in whole seconds, between `before` and
    // `archived`: `within` is short of its grace's end, `after` is past it.
    let before = now.load(std::sync::atomic::Ordering::SeqCst);
    let within = before + DAY - 2_000_000_000;
    let after = archived + DAY;
    w.boot.enable_retention_producers_for_test().unwrap();
    for _ in 0..3 {
        now.store(within, std::sync::atomic::Ordering::SeqCst);
        let report = w.boot.tick_retention_for_test(within).unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        assert_eq!(
            (report.attachment_calls, report.scratch_hints),
            (0, 0),
            "{report:?}"
        );
    }
    assert!(dir.join("keep").exists() && files.join("old.txt").exists());
    now.store(after, std::sync::atomic::Ordering::SeqCst);
    let mut collected = None;
    for _ in 0..3 {
        let report = w.boot.tick_retention_for_test(after).unwrap();
        assert!(report.failures.is_empty(), "{report:?}");
        if report.scratch_hints == 1 {
            collected = Some(report);
            break;
        }
    }
    let report = collected.expect("a tick after the grace hints the scratch");
    assert_eq!(report.attachment_calls, 1, "{report:?}");
    w.boot.scratch_archive.barrier().recv().unwrap();
    assert!(!dir.exists() && !files.exists());
    w.boot.shutdown().await.unwrap();
}

#[tokio::test]
async fn shutdown_joins_the_archive_worker_and_detaches_archived_scratch() {
    let mut w = world(&["t"]).await;
    let dir = w.scratch("t");
    w.archive("t");
    w.boot.shutdown().await.unwrap();
    assert!(!dir.exists());
    assert!(!w.owners.join("owners.db").exists());
}

#[tokio::test]
async fn host_attachment_removal_failure_after_save_does_not_prevent_scratch_detachment() {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let w = world(&["t"]).await;
    let dir = w.scratch("t");
    let root = w.boot.runtime.attachment_root().unwrap();
    let files = root.files("t").unwrap();
    files
        .file(
            "old.txt",
            rustix::fs::OFlags::CREATE | rustix::fs::OFlags::EXCL | rustix::fs::OFlags::WRONLY,
        )
        .unwrap()
        .write_all(b"attachment")
        .unwrap();
    std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let result = w.archive_result("t");
    std::fs::set_permissions(files.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    if std::fs::read_dir(files.path()).is_ok_and(|mut entries| entries.next().is_none()) {
        // A privileged test runner cannot inject a permission failure.
        return;
    }
    assert!(matches!(
        result,
        WorkspaceResult::Rejected(WorkspaceRejection::StorageFailed { .. })
    ));
    w.boot.scratch_archive.barrier().recv().unwrap();
    assert!(
        !dir.exists(),
        "saved archive is collectible despite attachment failure"
    );
}

#[tokio::test]
async fn test_seams_defer_retention_until_explicit_enable() {
    let mut w = world(&[]).await;
    assert!(w.boot.reclaim.is_none() && w.boot.auto_archive.is_none());
    assert!(w.boot.fixture_retention.is_some());
    w.boot.enable_retention_producers_for_test().unwrap();
    assert!(w.boot.reclaim.is_some() && w.boot.auto_archive.is_some());
    assert!(w.boot.fixture_retention.is_none());
    w.boot.enable_retention_producers_for_test().unwrap();
    w.boot.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_auto_archive_owner_and_its_future_deadlines_do_not_keep_the_core_busy() {
    let mut w = world(&["future-deadline"]).await;
    w.boot.enable_retention_producers_for_test().unwrap();
    assert!(w.boot.auto_archive.is_some());
    assert!(w.boot.retention_producer.is_open());
    assert!(!w.boot.busy());
    w.boot.shutdown().await.unwrap();
}
