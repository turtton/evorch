//! Thread-scoped scratch directories (ADR 0033).
//!
//! A thread's root run and its descendants share one directory whose path
//! depends only on the parent directory and the thread, so it survives
//! restores and root rebinding. Normal input, Stop and planned restart retain
//! its contents. Only an exclusive cold-start sweep or an authorized archive,
//! retention or explicit disposal may detach them.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use providers::{ContentBlock, Role};
use sandbox::ScratchRoot;
use sha2::{Digest, Sha256};

use crate::agent_loop::LoopState;
use crate::{AgentContext, AgentRuntime, RunId};

pub mod archive;
mod conditional_reset;
pub(crate) mod usage;
pub(crate) use conditional_reset::GraphDisposalKey;
#[cfg(test)]
fn assert_private_directory(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }
    #[cfg(windows)]
    windows_security::open_private(path).unwrap();
}

#[cfg(test)]
mod planner_tests;
#[cfg(test)]
#[path = "scratch/publication_tests.rs"]
pub(crate) mod publication_tests;

const NOTE_PREFIX: &str = "Temporary files (evorch): ";

/// Windows file tools use a host path. The isolated shell only gets the
/// separate directory created for its job.
pub(crate) const FILE_SCRATCH: &str = if cfg!(windows) {
    "the scratch directory"
} else {
    "$TMPDIR"
};

const WINDOWS_SHELL_SCRATCH: &str = "Isolated shell jobs cannot access the file tools' scratch directory. Each job has its own %EVORCH_SCRATCH%. Files there are discarded when the job ends.";

/// The thread scratch note. Its wording is fixed per platform: on macOS the
/// Seatbelt sandbox cannot remap paths (ADR 0052), so the shell's `~` is
/// `$TMPDIR/home`, `/tmp` cannot be written, and a new owner moves the
/// directory to a new path.
pub(crate) fn scratch_note(dir: &Path) -> String {
    if cfg!(windows) {
        format!(
            "{NOTE_PREFIX}The scratch directory for file tools is {}. Use this absolute path to share files between runs in this thread. Choose distinct names for parallel runs. Temporary files may be cleared on restart or cleanup. {WINDOWS_SHELL_SCRATCH}",
            dir.display()
        )
    } else if cfg!(target_os = "macos") {
        format!(
            "{NOTE_PREFIX}$TMPDIR is {}. Sandboxed and escalated shell commands and the file tools see this directory at the same absolute path, and every run in this thread shares it. In the sandboxed shell `~` is $TMPDIR/home and `/tmp` cannot be written, while the file tools see the real `~` and `/tmp`, so keep temporary files in $TMPDIR and refer to them by this absolute path. Give them names that parallel runs in this thread will not reuse. When evorch restarts or another process takes over the thread, the directory moves to a new path, the files kept are copied there, and you are told the new path.",
            dir.display()
        )
    } else {
        format!(
            "{NOTE_PREFIX}$TMPDIR is {}. Sandboxed and escalated shell commands and the file tools see this directory at the same absolute path, and every run in this thread shares it. `/tmp` and `~` point to different places in the shell and in the file tools, so keep temporary files in $TMPDIR and refer to them by this absolute path. Give them names that parallel runs in this thread will not reuse. The directory is emptied when evorch restarts or another process takes over the thread.",
            dir.display()
        )
    }
}

/// The note of a Planner that has its own scratch (see [`crate::RunConfig::planner_scratch`]).
/// It states the whole boundary once; nothing else tells the run about it.
pub(crate) fn dedicated_scratch_note(dir: &Path) -> String {
    if cfg!(windows) {
        return format!(
            "{NOTE_PREFIX}The private scratch directory for this run's file tools is {}. Use this absolute path. File tools can write only here. The project and allowed directories are read-only. All tools must stay isolated. Requests for network or unsandboxed access, including reads, are refused without review. Files here are temporary. {WINDOWS_SHELL_SCRATCH}",
            dir.display()
        );
    }
    let tmp = if cfg!(target_os = "macos") {
        "`/tmp` in the shell cannot be written"
    } else {
        "`/tmp` in the shell is the same directory"
    };
    format!(
        "{NOTE_PREFIX}$TMPDIR is {}, this run's own scratch. The shell and the file tools see it at the same absolute path, and {tmp}. It is the only place you can create files or run programs: the project root (with its `.git`), the allowed directories and the shared caches are read-only, and no other run's scratch is visible. The shell always stays sandboxed: a `sandbox_access` other than isolated, and a file tool's `unsandboxed` (reads included), are refused without review, so nothing outside the sandbox boundary can be read. Files here are not kept when evorch restarts or another process takes over, so do not rely on them across sessions.",
        dir.display()
    )
}

pub(crate) fn emptied_notice(dir: &Path) -> String {
    format!(
        "[runtime temporary files] {} was emptied during exclusive cold-start cleanup. Files saved there before are gone; recreate any you still need.",
        dir.display()
    )
}

fn has_current_note(context: &AgentContext, note: &str) -> bool {
    context
        .messages
        .iter()
        .filter(|message| message.role == Role::System)
        .flat_map(|message| &message.content)
        .any(|block| matches!(block, ContentBlock::Text { text } if text == note))
}

/// Add the note to the existing system message as its own block; never rewrite one.
pub(crate) fn push_system_note(context: &mut AgentContext, note: String) {
    if let Some(message) = context
        .messages
        .iter_mut()
        .find(|message| message.role == Role::System)
    {
        message.content.push(ContentBlock::Text { text: note });
    } else {
        context.push_system(&note);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ScratchKey {
    /// The thread bound by [`AgentRuntime::bind_thread_root`].
    Thread(String),
    /// A root run that no thread is bound to.
    Run(RunId),
}

impl ScratchKey {
    fn name(&self) -> String {
        match self {
            Self::Thread(thread) => thread_dir_name(thread),
            Self::Run(run) => format!("{RUN_DIR_PREFIX}{run}"),
        }
    }
}

/// Unbound runs live under `r.<run>`. The `.` keeps them apart from thread
/// directories, whose plain ids never contain one.
const RUN_DIR_PREFIX: &str = "r.";

/// The id itself for plain ids; `t.<digest>` for the rest. A plain id has only
/// `[A-Za-z0-9_-]`, so it can never equal a `t.<digest>` or `r.<run>` name.
fn thread_dir_name(thread: &str) -> String {
    if !thread.is_empty()
        && thread.len() <= 96
        && thread
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        thread.to_owned()
    } else {
        format!("t.{}", &hex_digest(thread.as_bytes())[..32])
    }
}

fn is_run_dir(name: &str) -> bool {
    name.starts_with(RUN_DIR_PREFIX)
}

fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What [`ThreadScratch::remove_thread`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScratchRemoval {
    pub removed_entries: usize,
    /// The directory is gone from disk.
    pub complete: bool,
}

/// A failed [`ThreadScratch::remove_thread`]: what it removed before it stopped.
#[derive(Debug)]
pub struct ScratchRemovalError {
    pub removed_entries: usize,
    pub error: io::Error,
}

impl std::fmt::Display for ScratchRemovalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} (after removing {} entries)",
            self.error, self.removed_entries
        )
    }
}

impl std::error::Error for ScratchRemovalError {}

/// Per-thread scratch directories under one parent.
#[derive(Debug)]
pub struct ThreadScratch {
    root: ScratchRoot,
    attachments: sandbox::attachments::AttachmentRoot,
    state: Mutex<State>,
    archive_wake: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
    #[cfg(feature = "idle-test-support")]
    before_close_cleanup: archive::CloseCleanupPause,
}

#[derive(Debug, Default)]
struct State {
    /// How many times this process actually detached each scratch directory.
    resets: HashMap<String, u64>,
    /// The directory and reset count each run last observed.
    seen: HashMap<RunId, (String, u64)>,
    /// Unbound root-run directories, which no thread owner releases.
    run_dirs: HashSet<String>,
    usage: HashMap<ScratchKey, usage::Usage>,
    archived: HashMap<String, u64>,
    archive_seen: HashMap<RunId, (String, u64)>,
    execution_keys: HashMap<(RunId, String), ScratchKey>,
    reset_effects: HashMap<GraphDisposalKey, bool>,
}

impl ThreadScratch {
    /// Private directories below the platform's scratch base. Each parent
    /// name incorporates the user and the first eight digits of the ownership
    /// root's digest. The full digest prevents a colliding root from sharing
    /// or sweeping another root's directories.
    ///
    /// # Errors
    /// Propagates [`ScratchRoot::fixed`] failures.
    pub fn for_ownership_root(ownership_root: &Path) -> io::Result<Self> {
        Self::for_ownership_root_in(&sandbox::scratch::base(), ownership_root)
    }

    /// [`Self::for_ownership_root`] with both parents under a custom `base`,
    /// so a test can keep them inside its temporary directory.
    ///
    /// # Errors
    /// Propagates [`ScratchRoot::fixed_for_owner_in`] failures.
    pub fn for_ownership_root_in(base: &Path, ownership_root: &Path) -> io::Result<Self> {
        let canonical = ownership_root.canonicalize()?;
        let digest = hex_digest(canonical.as_os_str().as_encoded_bytes());
        // Attachments use the complete ownership identity, not the scratch
        // parent's short hash (whose collision guard belongs only to scratch).
        Ok(Self::new(
            ScratchRoot::fixed_for_owner_in(base, &digest[..8], &digest, &canonical)?,
            sandbox::attachments::AttachmentRoot::for_scope_in(base, &canonical),
        ))
    }

    /// Isolated attachment root for a synthetic exclusive-writer fixture.
    #[cfg(any(test, feature = "recovery-test-support"))]
    pub fn with_fixture_attachments(mut self, root: sandbox::attachments::AttachmentRoot) -> Self {
        self.attachments = root;
        self
    }

    /// A private parent removed when this value drops, for standalone runtimes.
    ///
    /// # Errors
    /// Propagates directory creation failures.
    pub fn ephemeral() -> io::Result<Self> {
        let root = ScratchRoot::ephemeral()?;
        // Hidden from the per-thread directory names, and removed with the parent.
        let attachments =
            sandbox::attachments::AttachmentRoot::at(root.parent().join(".attachments"));
        Ok(Self::new(root, attachments))
    }

    /// Directories under a caller-chosen parent, such as a test's temporary directory.
    /// Attachments sit next to it as `<parent>.attachments`, so they stay with the caller's
    /// directory instead of `/var/tmp`.
    pub fn at(parent: PathBuf) -> Self {
        let attachments = match (parent.parent(), parent.file_name()) {
            (Some(base), Some(name)) if !base.as_os_str().is_empty() => {
                let mut name = name.to_os_string();
                name.push(".attachments");
                sandbox::attachments::AttachmentRoot::at(base.join(name))
            }
            _ => sandbox::attachments::AttachmentRoot::for_scope(&parent),
        };
        Self::new(ScratchRoot::at(parent), attachments)
    }

    fn new(root: ScratchRoot, attachments: sandbox::attachments::AttachmentRoot) -> Self {
        Self {
            attachments,
            root,
            state: Mutex::default(),
            archive_wake: Mutex::default(),
            #[cfg(feature = "idle-test-support")]
            before_close_cleanup: archive::CloseCleanupPause::default(),
        }
    }

    pub fn parent(&self) -> &Path {
        self.root.parent()
    }

    pub(crate) fn attachment_root(&self) -> sandbox::attachments::AttachmentRoot {
        self.attachments.clone()
    }

    /// The fixed directory of `thread_id`, whether or not it exists yet.
    pub fn thread_dir(&self, thread_id: &str) -> PathBuf {
        self.dir(&ScratchKey::Thread(thread_id.into()))
    }

    /// The directory of the unbound root run `run`, whether or not it exists yet.
    pub fn run_dir(&self, run: RunId) -> PathBuf {
        self.dir(&ScratchKey::Run(run))
    }

    pub(crate) fn dir(&self, key: &ScratchKey) -> PathBuf {
        let name = key.name();
        self.root
            .dir(&name)
            .unwrap_or_else(|_| self.root.parent().join(name))
    }

    pub(crate) fn prepare(&self, key: &ScratchKey) -> io::Result<PathBuf> {
        let name = key.name();
        let mut state = self.lock();
        if matches!(key, ScratchKey::Run(_)) {
            state.run_dirs.insert(name.clone());
        }
        self.root.prepare(&name)
    }

    /// Explicit reset for controlled cleanup/tests. Normal Send/Stop never call this.
    pub fn reset_thread(&self, thread_id: &str) {
        let name = thread_dir_name(thread_id);
        let mut state = self.lock();
        if self.discard(&name) {
            let count = state.resets.entry(name).or_default();
            *count = count.saturating_add(1);
        }
    }

    /// Explicit test cleanup, not the production thread lifetime.
    #[cfg(test)]
    fn release_thread(&self, thread_id: &str) {
        let name = thread_dir_name(thread_id);
        let mut state = self.lock();
        self.discard(&name);
        state.seen.retain(|_, (seen, _)| *seen != name);
    }

    /// Delete the directory of a thread whose deletion retention confirmed, entry by
    /// entry, and forget what this process noted about it once it is gone.
    ///
    /// `complete` in the result is true only when the directory no longer exists on
    /// disk; a tree larger than `max_entries` stays (partly emptied) and the next
    /// call continues. The call resolves `thread_id` through the same name mapping as
    /// every other operation, never follows a link and touches nothing outside the
    /// managed parent. Deletion is synchronous: nothing is queued, so the result is
    /// the state of the disk. Only the exclusive startup phase calls this (nothing can
    /// be using the directory then).
    ///
    /// # Errors
    /// Fails when the parent is not a private directory of this user or an entry
    /// cannot be unlinked (the path is in the message); the directory stays. The error
    /// carries the entries removed before the failure, which count against the caller's
    /// budget.
    pub fn remove_thread(
        &self,
        thread_id: &str,
        max_entries: usize,
    ) -> Result<ScratchRemoval, ScratchRemovalError> {
        let name = thread_dir_name(thread_id);
        let mut state = self.lock();
        let done = self
            .root
            .remove_bounded(&name, max_entries)
            .map_err(|failed| ScratchRemovalError {
                removed_entries: failed.removed_entries,
                error: failed.source,
            })?;
        if done.complete {
            state.seen.retain(|_, (seen, _)| *seen != name);
            state.resets.remove(&name);
        }
        Ok(ScratchRemoval {
            removed_entries: done.removed_entries,
            complete: done.complete,
        })
    }

    /// Whether `thread_id`'s directory exists now, without following a link. Only an
    /// explicit "not found" means it does not: any other failure to look is an error.
    ///
    /// # Errors
    /// Fails when the path cannot be examined (a loop, a permission error, ...).
    pub fn thread_dir_exists(&self, thread_id: &str) -> io::Result<bool> {
        self.root.exists(&thread_dir_name(thread_id))
    }

    /// Delete directories nobody can still be using: discarded trees, threads
    /// outside `live_threads`, and unbound runs unless another process may be live.
    pub fn sweep(&self, live_threads: &HashSet<String>, other_process_may_be_live: bool) {
        if other_process_may_be_live {
            return;
        }
        let mut state = self.lock();
        if let Err(error) = self.root.purge_trash() {
            tracing::warn!(%error, parent = %self.parent().display(), "scratch trash sweep failed");
        }
        let live = live_threads
            .iter()
            .map(|thread| thread_dir_name(thread))
            .collect::<HashSet<_>>();
        let names = match self.root.names() {
            Ok(names) => names,
            Err(error) => {
                tracing::warn!(%error, parent = %self.parent().display(), "scratch sweep failed");
                return;
            }
        };
        for name in names {
            let unused = if is_run_dir(&name) {
                !other_process_may_be_live
            } else {
                !live.contains(&name)
            };
            if unused && self.discard(&name) {
                let count = state.resets.entry(name).or_default();
                *count = count.saturating_add(1);
            }
        }
    }

    /// Whether `run` must be told its directory was emptied: a restored run
    /// that has not seen the latest reset. Each reset is reported once per run.
    pub(crate) fn take_emptied_notice(&self, key: &ScratchKey, run: RunId, restored: bool) -> bool {
        let name = key.name();
        let mut state = self.lock();
        let resets = state.resets.get(&name).copied().unwrap_or(0);
        let previous = state.seen.insert(run, (name.clone(), resets));
        restored
            && resets > 0
            && previous.is_none_or(|(seen, count)| seen != name || count < resets)
    }

    fn discard(&self, name: &str) -> bool {
        match self.root.discard(name) {
            Ok(removed) => removed,
            Err(error) => {
                tracing::warn!(%error, name, parent = %self.parent().display(), "scratch removal failed");
                false
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for ThreadScratch {
    fn drop(&mut self) {
        let names = std::mem::take(&mut self.lock().run_dirs);
        for name in names {
            self.discard(&name);
        }
    }
}

/// One run's scratch binding and the notices it still owes the model.
#[derive(Debug)]
pub(crate) struct RunScratch {
    pub(crate) dir: PathBuf,
    dedicated: bool,
    guidance_pending: bool,
    emptied_pending: bool,
    archived_pending: bool,
    binding: Option<(Arc<ThreadScratch>, ScratchKey, RunId, String)>,
    monitor: Option<tokio::task::JoinHandle<()>>,
}

impl RunScratch {
    pub(crate) const fn new(dir: PathBuf, emptied: bool) -> Self {
        Self {
            dir,
            dedicated: false,
            guidance_pending: false,
            emptied_pending: emptied,
            archived_pending: false,
            binding: None,
            monitor: None,
        }
    }

    /// New runs carry the note in their first system message. Restored runs keep
    /// their system message and get the note appended when it is missing or stale.
    pub(crate) fn attach(&mut self, context: &mut AgentContext, restored: bool) {
        let note = self.note();
        if restored {
            self.guidance_pending = !has_current_note(context, &note);
        } else {
            push_system_note(context, note);
        }
    }

    fn note(&self) -> String {
        if self.dedicated {
            dedicated_scratch_note(&self.dir)
        } else {
            scratch_note(&self.dir)
        }
    }

    /// The text to append before the next model request, at most once per run.
    pub(crate) fn take_pending(&mut self) -> Option<String> {
        let mut parts = Vec::new();
        if std::mem::take(&mut self.guidance_pending) {
            parts.push(format!("[runtime temporary files] {}", self.note()));
        }
        if std::mem::take(&mut self.emptied_pending) {
            parts.push(emptied_notice(&self.dir));
        }
        if std::mem::take(&mut self.archived_pending) {
            parts.push(format!("[runtime temporary files] {} was removed after this thread was archived and all scratch users finished. Files saved there before are gone; recreate any you still need.", self.dir.display()));
        }
        (!parts.is_empty()).then(|| parts.join("\n"))
    }
}

impl LoopState {
    pub(crate) fn scratch_dir(&self) -> Option<&Path> {
        self.scratch.as_ref().map(|scratch| scratch.dir.as_path())
    }

    pub(crate) fn prepare_scratch(&self, restored: bool) -> io::Result<Option<RunScratch>> {
        let Some(runtime) = self.runtime() else {
            return Ok(None);
        };
        let scratch = runtime.thread_scratch()?;
        let run = self.task.run_id;
        let dedicated = self.task.config.planner_scratch;
        let key = if dedicated {
            ScratchKey::Run(run)
        } else {
            runtime.scratch_key(run)
        };
        let incarnation = self.task.publication.incarnation();
        scratch.register_execution(&key, run, &incarnation)?;
        let dir = scratch.prepare(&key)?;
        let emptied = scratch.take_emptied_notice(&key, run, restored);
        let mut binding = RunScratch::new(dir, emptied);
        binding.dedicated = dedicated;
        binding.archived_pending = scratch.take_archived_notice(&key, run);
        binding.binding = Some((scratch, key, run, incarnation));
        Ok(Some(binding))
    }

    pub(crate) fn start_scratch_monitor(&mut self) {
        let Some(binding) = self.scratch.as_mut() else {
            return;
        };
        let Some((scratch, key, run, incarnation)) = binding.binding.clone() else {
            return;
        };
        if binding.monitor.is_some() {
            return;
        }
        let executor = Arc::clone(&self.shared.executor);
        // Subscribe before the first snapshot: terminal teardown cannot be missed.
        let Some(mut changed) = executor.subscribe_shell_job_changes() else {
            return;
        };
        scratch.sync_shell_users(&key, run, &executor);
        binding.monitor = Some(tokio::spawn(async move {
            loop {
                if changed.changed().await.is_err() {
                    let _ = scratch.register_user(
                        &key,
                        usage::ScratchUser::ObserverLost {
                            run,
                            incarnation: incarnation.clone(),
                        },
                    );
                    tracing::warn!(%run, "scratch shell observation closed; scratch retained");
                    return;
                }
                scratch.sync_shell_users(&key, run, &executor);
            }
        }));
    }
    pub(crate) fn release_scratch_usage(&self) {
        if let Some((scratch, key, run, incarnation)) =
            self.scratch.as_ref().and_then(|s| s.binding.as_ref())
        {
            scratch.sync_shell_users(key, *run, &self.shared.executor);
            scratch.release_execution(*run, incarnation);
        } else if let Some(runtime) = self.runtime() {
            runtime
                .release_scratch_execution(self.task.run_id, &self.task.publication.incarnation());
        }
    }
    pub(crate) fn sync_scratch_shell_users(&self) {
        if let Some((scratch, key, run, _)) = self.scratch.as_ref().and_then(|s| s.binding.as_ref())
        {
            scratch.sync_shell_users(key, *run, &self.shared.executor);
        }
    }
    pub(crate) fn resume_scratch(&mut self) -> io::Result<()> {
        if let Some(binding) = self.scratch.as_mut()
            && let Some((scratch, key, run, incarnation)) = &binding.binding
        {
            scratch.register_execution(key, *run, incarnation)?;
            let dir = scratch.prepare(key)?;
            if dir != binding.dir {
                return Err(io::Error::other("scratch path changed on resume"));
            }
            binding.archived_pending |= scratch.take_archived_notice(key, *run);
        }
        Ok(())
    }
    /// Called with the procedure context, so an interrupted request still
    /// retries its exact saved input first. Existing history is never edited.
    pub(crate) fn append_scratch_context(&mut self) {
        if self.boundary_context_deferred {
            return;
        }
        if let Some(text) = self.scratch.as_mut().and_then(RunScratch::take_pending) {
            self.context.push_user(&text);
            self.publish_message_count();
        }
    }
}

impl Drop for RunScratch {
    fn drop(&mut self) {
        if let Some(monitor) = self.monitor.take() {
            monitor.abort();
        }
    }
}
/// An idle observation for an attachment bucket. Runs on any scratch key may
/// mount ancestor attachments, so keys other than the target also matter.
pub struct CloseAttachmentUsage {
    scratch: Arc<ThreadScratch>,
    epochs: HashMap<ScratchKey, u64>,
}

impl CloseAttachmentUsage {
    /// The caller still holds the attachment lock used to check the close.
    pub fn remove(self, thread: &str, close: storage::CloseCleanupObservation) -> io::Result<bool> {
        self.scratch
            .publish_archive(
                archive::CleanupTarget::Attachments,
                archive::ArchiveAuthorization::Close(close),
                |state| {
                    state.usage.len() == self.epochs.len()
                        && state.usage.iter().all(|(key, usage)| {
                            usage.users.is_empty() && self.epochs.get(key) == Some(&usage.epoch)
                        })
                },
                |_| self.scratch.attachments.remove_thread(thread).map(|_| ()),
            )
            .map(|removed| removed.is_some())
    }
}

impl AgentRuntime {
    /// Called before checking a saved close under the attachment lock. No
    /// filesystem or DB wait is moved under the usage gate.
    pub fn observe_close_attachment_usage(&self) -> io::Result<Option<CloseAttachmentUsage>> {
        let Some(context) = self.shared.disposal_context.get() else {
            return Ok(None);
        };
        let Some(store) = self.shared.run_store.get() else {
            return Ok(None);
        };
        if !context.validate(&store.db_path)? {
            return Ok(None);
        }
        let Some(scratch) = self
            .shared
            .thread_scratch
            .lock()
            .ok()
            .and_then(|s| s.clone())
        else {
            return Ok(None);
        };
        let state = scratch.lock();
        if state
            .usage
            .values()
            .any(|usage| usage.epoch == u64::MAX || !usage.users.is_empty())
        {
            return Ok(None);
        }
        let epochs = state
            .usage
            .iter()
            .map(|(key, value)| (key.clone(), value.epoch))
            .collect();
        drop(state);
        Ok(Some(CloseAttachmentUsage { scratch, epochs }))
    }

    /// Resolve keys before taking registration/index locks: scratch_key reads
    /// goals and runs. The hook itself must never perform those lookups.
    pub(crate) fn scratch_publication_keys(
        &self,
        runs: impl IntoIterator<Item = RunId>,
    ) -> Vec<ScratchKey> {
        runs.into_iter().map(|run| self.scratch_key(run)).collect()
    }

    /// A cold restored child has no RunEntry yet, so its known parent must
    /// supply the delegation root when the child itself has no thread binding.
    /// Resolve this before registration locks, just like scratch_publication_keys.
    pub(crate) fn restored_scratch_publication_key(
        &self,
        run: RunId,
        parent: Option<RunId>,
    ) -> ScratchKey {
        self.thread_of_run(run).map_or_else(
            || self.scratch_key(parent.unwrap_or(run)),
            ScratchKey::Thread,
        )
    }

    /// In the existing publication critical section, invalidate earlier unused
    /// observations without registering a user or producing a model notice.
    /// Deliberately do not call thread_scratch(): an unset runtime stays unset.
    pub(crate) fn advance_scratch_epochs(&self, keys: &[ScratchKey]) {
        let scratch = self
            .shared
            .thread_scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(scratch) = scratch {
            for key in keys {
                scratch.advance_usage_epoch(key);
            }
        }
    }

    pub(crate) fn release_scratch_execution(&self, run: RunId, incarnation: &str) {
        let scratch = self
            .shared
            .thread_scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(scratch) = scratch {
            scratch.release_execution(run, incarnation);
        }
    }

    /// Share the same scratch instance used by exclusive cold-start cleanup.
    /// Normal starts, stops and planned restarts preserve thread scratch.
    pub fn set_thread_scratch(&self, scratch: Arc<ThreadScratch>) {
        *self
            .shared
            .thread_scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(scratch);
    }

    /// The scratch the runtime already has; none is created for a caller that only looks.
    pub(crate) fn existing_thread_scratch(&self) -> Option<Arc<ThreadScratch>> {
        self.shared
            .thread_scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn thread_scratch(&self) -> io::Result<Arc<ThreadScratch>> {
        let mut scratch = self
            .shared
            .thread_scratch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(scratch) = scratch.as_ref() {
            return Ok(Arc::clone(scratch));
        }
        let created = Arc::new(ThreadScratch::ephemeral()?);
        *scratch = Some(Arc::clone(&created));
        Ok(created)
    }

    /// Whether a delegated Planner can be given a dedicated scratch: its own sandbox needs a
    /// sandbox root, and a benchmark recording has no such sandbox.
    pub(crate) fn planner_scratch_available(&self) -> bool {
        self.shared
            .sandbox_root
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
            && self.shared.benchmark_recording.get().is_none()
    }

    /// The bound thread of `run`'s delegation tree, else its root run.
    pub(crate) fn scratch_key(&self, run: RunId) -> ScratchKey {
        self.thread_of_run(run).map_or_else(
            || ScratchKey::Run(self.run_root(run).unwrap_or(run)),
            ScratchKey::Thread,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_scope_refuses_missing_and_symlink_loop_ownership_roots() {
        let temp = tempfile::tempdir().unwrap();
        assert!(ThreadScratch::for_ownership_root(&temp.path().join("missing")).is_err());
        let loop_path = temp.path().join("loop");
        test_support::files::symlink_dir(&loop_path, &loop_path).unwrap();
        assert!(ThreadScratch::for_ownership_root(&loop_path).is_err());
    }

    #[test]
    fn attachment_scope_is_the_full_canonical_ownership_root() {
        let ownership = tempfile::tempdir().unwrap();
        let alias = ownership.path().join(".");
        let scratch = ThreadScratch::for_ownership_root(&alias).unwrap();
        let expected = sandbox::attachments::AttachmentRoot::for_scope(
            &ownership.path().canonicalize().unwrap(),
        );
        assert_eq!(scratch.attachment_root().path(), expected.path());
        assert_eq!(
            ThreadScratch::for_ownership_root(ownership.path())
                .unwrap()
                .attachment_root()
                .path(),
            expected.path()
        );
        assert_ne!(
            scratch.attachment_root().path(),
            sandbox::attachments::AttachmentRoot::for_scope(scratch.parent()).path()
        );
    }

    // Given: a scratch under a caller-chosen parent / When: asking for its attachments /
    // Then: they stay beside that parent, never under /var/tmp
    #[test]
    fn a_scratch_at_a_chosen_parent_keeps_its_attachments_beside_it() {
        let base = tempfile::tempdir().unwrap();
        let at = ThreadScratch::at(base.path().join("scratch"));
        assert_eq!(
            at.attachment_root().path(),
            base.path().join("scratch.attachments")
        );
        at.attachment_root().files("thread").unwrap();
        assert!(base.path().join("scratch.attachments").is_dir());
    }

    // Given: thread ids and unbound runs / When: deriving directories / Then: they depend
    // only on the parent and the key, are distinct, and hostile ids stay one component
    #[test]
    fn directories_depend_only_on_parent_and_key() {
        let base = tempfile::tempdir().unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let thread = scratch.thread_dir("thread-1");
        let name = |dir: &Path| {
            ScratchRoot::name_of_entry(dir.file_name().unwrap().to_str().unwrap()).to_owned()
        };
        assert_eq!(thread.parent().unwrap(), base.path().join("scratch"));
        assert_eq!(name(&thread), "thread-1");
        assert_eq!(
            ThreadScratch::at(base.path().join("scratch")).thread_dir("thread-1"),
            thread
        );
        assert_ne!(scratch.thread_dir("thread-2"), thread);
        assert_eq!(
            name(&scratch.dir(&ScratchKey::Run(RunId::new(7)))),
            "r.run-7"
        );
        // Plain ids are used as they are, so an id shaped like a run or digest name
        // must still land on a name no other key can produce.
        let names = ["run-7", "r-run-7", "t-thread-1", "r.run-7", "t.abc"]
            .map(|id| std::ffi::OsString::from(name(&scratch.thread_dir(id))));
        assert_eq!(names[..3], ["run-7", "r-run-7", "t-thread-1"]);
        for name in &names[3..] {
            assert!(name.to_str().unwrap().starts_with("t."), "{name:?}");
        }
        let run_name = name(&scratch.dir(&ScratchKey::Run(RunId::new(7))));
        assert!(names.iter().all(|other| *other != *run_name));
        for hostile in ["../escape", "a/b", "", &"x".repeat(200)] {
            let dir = scratch.thread_dir(hostile);
            assert_eq!(dir.parent(), Some(scratch.parent()), "{hostile:?}");
            assert!(dir.file_name().unwrap().to_str().unwrap().starts_with("t."));
        }
        assert_ne!(scratch.thread_dir("a/b"), scratch.thread_dir("a/c"));
    }

    // Given: two ownership roots / When: deriving parents / Then: they are per-root,
    // per-user and stable for the same root
    #[test]
    fn ownership_roots_get_separate_fixed_parents() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let a = ThreadScratch::for_ownership_root(first.path()).unwrap();
        let b = ThreadScratch::for_ownership_root(second.path()).unwrap();
        assert_ne!(a.parent(), b.parent());
        assert_eq!(
            a.parent(),
            ThreadScratch::for_ownership_root(first.path())
                .unwrap()
                .parent()
        );
        #[cfg(unix)]
        let uid = std::fs::metadata(first.path()).map(|meta| {
            use std::os::unix::fs::MetadataExt;
            meta.uid()
        });
        let name = a.parent().file_name().unwrap().to_str().unwrap().to_owned();
        #[cfg(windows)]
        let scope = name.strip_prefix("evo-user-").unwrap();
        #[cfg(unix)]
        let scope = name
            .strip_prefix(&format!("evo-{}-", uid.unwrap()))
            .unwrap();
        assert!(scope.len() == 8 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!a.parent().exists(), "the parent is created lazily");
    }

    // Given: a real thread's scratch under a fixed parent / When: a socket is bound in a
    // temporary directory below it, as tools do under $TMPDIR / Then: the path fits
    // sun_path and the bind succeeds
    #[cfg(unix)]
    #[test]
    fn a_socket_in_a_temporary_directory_below_the_scratch_binds() {
        use std::os::unix::net::UnixListener;
        struct Parent(PathBuf);
        impl Drop for Parent {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        use std::os::unix::fs::MetadataExt;
        const THREAD: &str = "thread-9gkyvvvf";
        // sun_path holds 108 bytes including the terminating NUL.
        const SUN_PATH_MAX: usize = 107;
        let root = tempfile::tempdir().unwrap();
        let uid = std::fs::metadata(root.path()).unwrap().uid();
        let scratch = ThreadScratch::for_ownership_root(root.path()).unwrap();
        // The guard only exists once prepare succeeded, so a failure (such as a scope
        // collision with a live root) never removes a parent this test does not own.
        let dir = scratch.prepare(&ScratchKey::Thread(THREAD.into())).unwrap();
        let _cleanup = Parent(scratch.parent().to_path_buf());
        let temporary = tempfile::tempdir_in(&dir).unwrap();
        // Long enough that the previous layout could not hold it, short enough for this one.
        let name = format!("evorch-{}.sock", "0123456789abcdef".repeat(2));
        let socket = temporary.path().join(&name);
        let previous = PathBuf::from(format!(
            "/var/tmp/evorch-scratch-{uid}-{}/t-{THREAD}",
            "0123456789abcdef"
        ))
        .join(temporary.path().file_name().unwrap())
        .join(&name);
        assert!(previous.as_os_str().len() > SUN_PATH_MAX);
        assert!(
            socket.as_os_str().len() <= SUN_PATH_MAX,
            "{}",
            socket.display()
        );
        UnixListener::bind(&socket).unwrap();
    }

    // Given: a prepared thread directory with a file / When: the owner resets and then
    // releases it / Then: reset empties it, release deletes it, and the parent is 0700
    #[test]
    fn reset_empties_and_release_deletes_the_thread_directory() {
        let base = tempfile::tempdir().unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let key = ScratchKey::Thread("thread".into());
        let dir = scratch.prepare(&key).unwrap();
        assert_private_directory(scratch.parent());
        std::fs::write(dir.join("file"), "old").unwrap();
        scratch.prepare(&key).unwrap();
        scratch.reset_thread("thread");
        assert!(!dir.exists());
        assert_eq!(scratch.prepare(&key).unwrap(), dir);
        assert!(!dir.join("file").exists());
        scratch.release_thread("thread");
        assert!(!dir.exists());
    }

    // Given: plain and digest-named thread directories next to other threads' and
    // runs' directories, an unrelated tree, and a link out of the thread directory
    // When: one thread is removed
    // Then: only that thread's tree goes (by either name form), the link is removed
    // without being followed, a missing directory reads as complete with nothing
    // removed, and nothing outside the managed parent is touched.
    #[test]
    fn remove_thread_resolves_both_name_forms_and_leaves_everything_else() {
        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let odd = "thread/with.dots";
        let prepare = |key: ScratchKey| scratch.prepare(&key).unwrap();
        let plain = prepare(ScratchKey::Thread("gone".into()));
        let digest = prepare(ScratchKey::Thread(odd.into()));
        let other = prepare(ScratchKey::Thread("other".into()));
        let run = prepare(ScratchKey::Run(RunId::new(3)));
        std::fs::write(plain.join("file"), "x").unwrap();
        std::fs::create_dir_all(plain.join("deep/er")).unwrap();
        std::fs::write(plain.join("deep/er/leaf"), "x").unwrap();
        test_support::files::symlink_dir(&outside, plain.join("link-out")).unwrap();

        assert!(scratch.thread_dir_exists("gone").unwrap());
        let first = scratch.remove_thread("gone", usize::MAX).unwrap();
        assert!(first.complete && first.removed_entries > 4, "{first:?}");
        assert!(scratch.remove_thread(odd, usize::MAX).unwrap().complete);
        let absent = scratch.remove_thread("gone", usize::MAX).unwrap();
        assert_eq!(
            absent,
            ScratchRemoval {
                removed_entries: 0,
                complete: true
            }
        );
        assert!(!scratch.thread_dir_exists("gone").unwrap());

        assert!(!plain.exists() && !digest.exists());
        assert!(other.is_dir() && run.is_dir());
        assert!(
            outside.join("keep").is_file(),
            "a link is removed, not followed"
        );
    }

    // Given: a tree larger than the entry budget / When: removing in steps
    // Then: no call removes more than the budget or claims completion early, the tree
    // shrinks monotonically and the call that unlinks the directory reports it.
    #[test]
    fn remove_thread_is_bounded_per_call_and_completes_only_when_the_directory_is_gone() {
        let base = tempfile::tempdir().unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let dir = scratch.prepare(&ScratchKey::Thread("big".into())).unwrap();
        for index in 0..10 {
            std::fs::create_dir_all(dir.join(format!("d{index}/sub"))).unwrap();
            std::fs::write(dir.join(format!("d{index}/sub/f")), "x").unwrap();
            std::fs::write(dir.join(format!("f{index}")), "x").unwrap();
        }
        let mut total = 0;
        let mut calls = 0;
        loop {
            let step = scratch.remove_thread("big", 7).unwrap();
            assert!(step.removed_entries <= 7);
            total += step.removed_entries;
            calls += 1;
            assert_eq!(
                step.complete,
                !dir.exists(),
                "complete means gone from disk"
            );
            if step.complete {
                break;
            }
            assert!(calls < 100);
        }
        // `prepare` also lays out the HOME skeleton, so count what was really there.
        assert!(
            total >= 40 && calls >= 6,
            "{total} entries in {calls} calls"
        );
        let zero = ThreadScratch::at(base.path().join("scratch2"));
        let dir = zero.prepare(&ScratchKey::Thread("t".into())).unwrap();
        let none = zero.remove_thread("t", 0).unwrap();
        assert_eq!(
            none,
            ScratchRemoval {
                removed_entries: 0,
                complete: false
            }
        );
        assert!(dir.exists(), "a zero budget removes nothing and says so");
    }

    // Given: a directory an unlink cannot empty (its parent is read-only)
    // When: removing it
    // Then: the call fails with the path, the directory stays and is never reported
    // complete; once the obstacle is gone the same call finishes the job.
    #[test]
    fn remove_thread_reports_a_failed_unlink_and_retries_to_completion() {
        let base = tempfile::tempdir().unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let dir = scratch
            .prepare(&ScratchKey::Thread("stuck".into()))
            .unwrap();
        let locked = dir.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("file"), "x").unwrap();
        let Some(guard) = test_support::files::deny_unlink(&locked.join("file")) else {
            return;
        };
        let error = scratch.remove_thread("stuck", usize::MAX).unwrap_err();
        #[cfg(unix)]
        assert_eq!(error.error.kind(), io::ErrorKind::PermissionDenied);
        #[cfg(windows)]
        assert_eq!(error.error.raw_os_error(), Some(32)); // ERROR_SHARING_VIOLATION
        assert!(error.to_string().contains("locked"), "{error}");
        assert!(dir.exists(), "a failed deletion leaves the directory");

        drop(guard);
        assert!(scratch.remove_thread("stuck", usize::MAX).unwrap().complete);
        assert!(!dir.exists());
    }

    // Given: a reset thread / When: runs observe it / Then: only restored runs that have
    // not seen this reset are told, once each, and a later reset is reported again
    #[test]
    fn emptied_notice_is_reported_once_per_run_and_reset() {
        let base = tempfile::tempdir().unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let key = ScratchKey::Thread("thread".into());
        let (fresh, restored) = (RunId::new(1), RunId::new(2));
        assert!(!scratch.take_emptied_notice(&key, restored, true));
        scratch.prepare(&key).unwrap();
        scratch.reset_thread("thread");
        assert!(!scratch.take_emptied_notice(&key, fresh, false));
        assert!(!scratch.take_emptied_notice(&key, fresh, true));
        assert!(scratch.take_emptied_notice(&key, restored, true));
        assert!(!scratch.take_emptied_notice(&key, restored, true));
        scratch.prepare(&key).unwrap();
        scratch.reset_thread("thread");
        assert!(scratch.take_emptied_notice(&key, restored, true));
        let other = ScratchKey::Thread("other".into());
        assert!(!scratch.take_emptied_notice(&other, RunId::new(3), true));
    }

    // Given: thread, unbound-run and discarded directories / When: sweeping / Then: only
    // live threads stay, and run directories stay while another process may be live
    #[test]
    fn sweep_requires_exclusion_and_preserves_protected_threads() {
        let base = tempfile::tempdir().unwrap();
        let scratch = ThreadScratch::at(base.path().join("scratch"));
        let live = scratch.prepare(&ScratchKey::Thread("live".into())).unwrap();
        let dead = scratch.prepare(&ScratchKey::Thread("dead".into())).unwrap();
        let run = scratch.prepare(&ScratchKey::Run(RunId::new(9))).unwrap();
        let threads = HashSet::from(["live".to_owned()]);
        scratch.sweep(&threads, true);
        assert!(live.exists() && run.exists() && dead.exists());
        scratch.sweep(&threads, false);
        assert!(live.exists() && !run.exists() && !dead.exists());
    }

    // Given the old Unix instructions saved on Windows, restoring keeps the
    // original messages and appends the correct paths once before the next call.
    #[cfg(windows)]
    #[test]
    fn windows_file_scratch_is_distinct_from_each_shell_job() {
        let dir = PathBuf::from(r"C:\Users\example\AppData\Local\作業 資料\thread");
        for dedicated in [false, true] {
            let mut binding = RunScratch::new(dir.clone(), false);
            binding.dedicated = dedicated;
            let note = binding.note();
            assert!(note.contains(dir.to_str().unwrap()));
            assert!(note.contains("%EVORCH_SCRATCH%"));
            assert!(note.contains("discarded when the job ends"));
            assert!(!note.contains("$TMPDIR") && !note.contains("/tmp"));
            assert_eq!(note.contains("share files between runs"), !dedicated);
            assert_eq!(note.contains("refused without review"), dedicated);

            let mut context = AgentContext::new(RunId::new(1), agents::Role::Worker);
            context.push_system(&format!("{NOTE_PREFIX}$TMPDIR is {}.", dir.display()));
            let original = context.messages.clone();
            binding.attach(&mut context, true);
            assert_eq!(context.messages, original);
            assert_eq!(
                binding.take_pending().unwrap(),
                format!("[runtime temporary files] {note}")
            );
            assert!(binding.take_pending().is_none());
            let mut current = AgentContext::new(RunId::new(2), agents::Role::Worker);
            binding.attach(&mut current, false);
            assert!(has_current_note(&current, &note));
            binding.attach(&mut current, true);
            assert!(binding.take_pending().is_none());
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_capture_paths_refer_to_the_file_scratch_directory() {
        for (spec, field) in [
            (crate::artifacts::render_spec("render_artifact"), "path"),
            (
                crate::image_generation::spec("generate_image"),
                "output_path",
            ),
        ] {
            let field_hint = spec.input_schema["properties"][field]["description"]
                .as_str()
                .unwrap();
            for text in [field_hint, &spec.description] {
                assert!(text.contains("the scratch directory"), "{text}");
                assert!(!text.contains("$TMPDIR") && !text.contains("%EVORCH_SCRATCH%"));
            }
        }
    }

    // Given: new and restored contexts / When: attaching a scratch / Then: new runs get a
    // system block, restored runs without the current note get it appended once
    #[test]
    fn restored_runs_without_the_note_get_it_appended_once() {
        let dir = PathBuf::from("/var/tmp/evo-1-x/thread");
        let attach = |context: &mut AgentContext, dir: &Path, restored, emptied| {
            let mut binding = RunScratch::new(dir.to_path_buf(), emptied);
            binding.attach(context, restored);
            binding
        };
        let mut fresh = AgentContext::new(RunId::new(1), agents::Role::Worker);
        fresh.push_system("base");
        let mut binding = attach(&mut fresh, &dir, false, false);
        assert_eq!(fresh.messages[0].content.len(), 2);
        assert!(binding.take_pending().is_none());

        let mut restored = AgentContext::new(RunId::new(2), agents::Role::Worker);
        restored.push_system("base");
        let before = restored.messages.clone();
        let mut binding = attach(&mut restored, &dir, true, true);
        assert_eq!(
            restored.messages, before,
            "the system message is never rewritten"
        );
        let pending = binding.take_pending().unwrap();
        assert!(pending.contains(&scratch_note(&dir)));
        assert!(pending.contains(&emptied_notice(&dir)));
        assert!(binding.take_pending().is_none());

        let mut current = fresh.clone();
        assert!(
            attach(&mut current, &dir, true, false)
                .take_pending()
                .is_none()
        );
        assert!(
            attach(&mut current, &dir.join("moved"), true, false)
                .take_pending()
                .is_some(),
            "a stale path is corrected"
        );
    }
}

#[cfg(test)]
mod sweep_tests;
