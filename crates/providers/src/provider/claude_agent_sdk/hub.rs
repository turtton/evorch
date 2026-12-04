//! Process-wide state of the resident SDK sessions (ADR 0048, decision 1).
//!
//! One session belongs to one evorch run. Provider clients are rebuilt on every
//! settings reload while runs keep going, so the sessions live here and not in a
//! client: a reload must not kill a run's session, and a terminal run must be able
//! to end its own, whichever client served it.
//!
//! A request *takes* its session out of the table and puts it back when the step
//! finished. If the request is abandoned (the run was cancelled) the session is
//! dropped with the request, which kills the Claude Code process group: a session
//! that was cut in the middle of an inference is never reused.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError, RwLock},
};

use sandbox::SpawnLedger;

use super::session::BridgeSession;

/// What the core owns on behalf of every session: the ledger that accounts for each
/// child, and this process's directory for the SDK's transcript copies.
#[derive(Clone)]
pub(super) struct HostServices {
    pub ledger: SpawnLedger,
    pub work_root: PathBuf,
}

static HOST: RwLock<Option<HostServices>> = RwLock::new(None);
static SESSIONS: Mutex<Option<HashMap<String, Slot>>> = Mutex::new(None);
static RETIRING: Mutex<Vec<tokio::task::JoinHandle<()>>> = Mutex::new(Vec::new());
/// Requests that hold a run's slot: a request abandoned by a cancellation is dropped
/// on its own task, a moment after the run ended.
static IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Installs the core's ledger and a transcript directory of its own under `base`
/// (`base/<pid>`, so a core that overlaps this one in a planned handoff keeps its
/// copies), after removing what dead processes left there. Returns how many stale
/// directories were removed.
///
/// # Errors
/// A stale directory could not be removed. The services are installed regardless.
pub fn install_host_services(ledger: SpawnLedger, base: &Path) -> std::io::Result<usize> {
    let swept = sweep_stale_sessions(base);
    *HOST.write().unwrap_or_else(PoisonError::into_inner) = Some(HostServices {
        ledger,
        work_root: base.join(std::process::id().to_string()),
    });
    swept
}

pub(super) fn host_services() -> Option<HostServices> {
    HOST.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// A session directory. Removing it is what ends the transcript copy.
pub(super) struct WorkDir(pub PathBuf);

impl WorkDir {
    /// Removes the directory, trying again a few times: a socket or file that the
    /// just-stopped session's helpers were still tearing down can make one attempt
    /// fail with "directory not empty". Only the last failure is reported.
    async fn remove(&self) {
        let mut last = None;
        for _ in 0..10 {
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => return,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
                Err(error) => last = Some(error),
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        if let Some(error) = last {
            tracing::warn!(path = %self.0.display(), %error, "could not remove a Claude Agent SDK session directory");
        }
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %self.0.display(), %error, "could not remove a Claude Agent SDK session directory");
        }
    }
}

/// The agreement between one run and its session. Dropping it, however that comes
/// about (the run ended, the request was abandoned, a step failed), kills the process
/// group and only then removes the transcript copy, on a task that
/// [`wait_retired`] can wait for.
pub(super) struct RunSession {
    bridge: Option<BridgeSession>,
    work: Option<WorkDir>,
    pub profile: String,
    pub model: String,
    pub system_digest: String,
    pub catalog_digest: String,
    pub generation: super::client::Generation,
    /// Shapes of the host messages the session already holds, in order.
    pub history: Vec<String>,
    /// Call IDs of the last assistant batch, until the host answers them.
    pub pending: Vec<String>,
    pub turns: u64,
}

impl RunSession {
    pub(super) fn new(
        bridge: BridgeSession,
        work: WorkDir,
        profile: String,
        model: String,
        system_digest: String,
        catalog_digest: String,
        generation: super::client::Generation,
    ) -> Self {
        Self {
            bridge: Some(bridge),
            work: Some(work),
            profile,
            model,
            system_digest,
            catalog_digest,
            generation,
            history: Vec::new(),
            pending: Vec::new(),
            turns: 0,
        }
    }

    pub(super) fn bridge(&mut self) -> &mut BridgeSession {
        self.bridge.as_mut().expect("a live session has its bridge")
    }
}

impl Drop for RunSession {
    fn drop(&mut self) {
        let (Some(mut bridge), work) = (self.bridge.take(), self.work.take()) else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let task = handle.spawn(async move {
                    if let Err(error) = bridge.kill().await {
                        tracing::warn!(%error, "the Claude Agent SDK bridge could not be confirmed stopped");
                    }
                    if let Some(work) = work {
                        work.remove().await;
                    }
                });
                let mut retiring = RETIRING.lock().unwrap_or_else(PoisonError::into_inner);
                retiring.retain(|task| !task.is_finished());
                retiring.push(task);
            }
            Err(_) => {
                drop(bridge);
                drop(work);
            }
        }
    }
}

enum Slot {
    Idle(Box<RunSession>),
    Busy,
}

fn table() -> MutexGuard<'static, Option<HashMap<String, Slot>>> {
    SESSIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Proof that this request owns the run's slot. Dropping it without handing the
/// session back (cancellation, failure) frees the slot.
pub(super) struct Reservation {
    run_id: String,
    armed: bool,
}

pub(super) enum Taken {
    Session(Box<RunSession>),
    Absent,
}

/// # Errors
/// Another request of the same run is still working on its session.
pub(super) fn take(run_id: &str) -> Result<(Reservation, Taken), String> {
    let mut guard = table();
    let slots = guard.get_or_insert_with(HashMap::new);
    let taken = match slots.remove(run_id) {
        Some(Slot::Busy) => {
            slots.insert(run_id.to_owned(), Slot::Busy);
            return Err(format!("{run_id} already has a request in flight"));
        }
        Some(Slot::Idle(session)) => Taken::Session(session),
        None => Taken::Absent,
    };
    IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    slots.insert(run_id.to_owned(), Slot::Busy);
    Ok((
        Reservation {
            run_id: run_id.to_owned(),
            armed: true,
        },
        taken,
    ))
}

impl Reservation {
    /// Gives the session back. If the run ended while the request ran, the slot is
    /// gone and the session is retired instead of being kept for nobody.
    pub(super) fn put(mut self, session: Box<RunSession>) {
        self.armed = false;
        let kept = {
            let mut guard = table();
            let slots = guard.get_or_insert_with(HashMap::new);
            match slots.get(&self.run_id) {
                Some(Slot::Busy) => {
                    slots.insert(self.run_id.clone(), Slot::Idle(session));
                    None
                }
                _ => Some(session),
            }
        };
        drop(kept);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // Last, so a session dropped by the same request is already retiring.
        let _decrement = Decrement;
        if self.armed {
            let mut guard = table();
            if let Some(slots) = guard.as_mut()
                && matches!(slots.get(&self.run_id), Some(Slot::Busy))
            {
                slots.remove(&self.run_id);
            }
        }
    }
}

/// The run reached a terminal state: end its session, its Claude Code process
/// group and its transcript copy. Safe for a run that never used the SDK.
pub fn release_run(run_id: &str) {
    let slot = table().as_mut().and_then(|slots| slots.remove(run_id));
    drop(slot);
}

/// Waits until every session ended by [`release_run`] is confirmed stopped and its
/// directory is removed. For a graceful core stop and for tests: a terminal run
/// returns before its process group is confirmed gone.
pub async fn wait_retired() {
    // A request abandoned by the end of its run (up to 30 s) is dropped on its own
    // task; its session starts retiring only then.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst) > 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let tasks = std::mem::take(&mut *RETIRING.lock().unwrap_or_else(PoisonError::into_inner));
    for task in tasks {
        let _ = task.await;
    }
}

struct Decrement;

impl Drop for Decrement {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Number of runs that currently hold a session (or a request on one).
pub fn live_sessions() -> usize {
    table().as_ref().map_or(0, HashMap::len)
}

/// Removes the session directories of processes that are gone (a crash or a kill).
/// Sessions cannot be resumed in this build, so each such copy is garbage. A
/// directory whose process is still alive is another core and is left alone.
fn sweep_stale_sessions(base: &Path) -> std::io::Result<usize> {
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let own = std::process::id().to_string();
    let mut removed = 0;
    let mut first_error = None;
    for entry in entries {
        let path = entry?.path();
        let alive = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name != own && Path::new("/proc").join(name).exists());
        if alive {
            continue;
        }
        let result = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => removed += 1,
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(removed), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dead_cores_session_copies_are_removed_and_a_live_one_is_left() {
        let base = tempfile::tempdir().unwrap();
        // pid 0 is never a process; the parent of this test process is alive.
        let dead = base.path().join("4294967295");
        let alive = base
            .path()
            .join(std::os::unix::process::parent_id().to_string());
        let own = base.path().join(std::process::id().to_string());
        for dir in [&dead, &alive, &own] {
            std::fs::create_dir_all(dir.join("session")).unwrap();
        }
        assert_eq!(sweep_stale_sessions(base.path()).unwrap(), 2);
        assert!(!dead.exists(), "a dead process's copy is garbage");
        assert!(
            !own.exists(),
            "this pid's directory is from an earlier incarnation"
        );
        assert!(
            alive.exists(),
            "a live core's copies are not ours to remove"
        );
        assert_eq!(
            sweep_stale_sessions(&base.path().join("absent")).unwrap(),
            0
        );
    }
}
