//! A successful shell may publish one atomic set of edits. Keep the
//! registered owner through the transaction and any uncertain-outcome check.
use super::super::{Workspace, directory::Generation};
use super::{ChildEntry, Launch, Request};
use crate::{PathAccess, ledger::FenceState, upload::normalized_root};
use std::{
    cell::Cell,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows_security::{appcontainer::PendingEdit, overlap};

// Starts only after retirement, when an active supervisor has already
// received its streams. A stalled caller cannot pin an owner indefinitely.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(5);

const RUNNING: u8 = 0;
const STOPPED: u8 = 1;
const COMMITTING: u8 = 2;
const COMMITTED: u8 = 3;
const FAILED: u8 = 4;
const CANCELLED: u8 = 5;
const TIMED_OUT: u8 = 6;

#[derive(Default)]
pub(super) struct Control(AtomicU8);

/// A shell edit can settle while the supervisor is draining output.
#[derive(Debug, Eq, PartialEq)]
pub enum EditOutcome {
    Committed,
    Cancelled,
    TimedOut,
}

impl Control {
    pub(super) fn stop(&self) -> bool {
        matches!(
            self.0
                .compare_exchange(RUNNING, STOPPED, Ordering::AcqRel, Ordering::Acquire),
            Ok(_) | Err(STOPPED)
        )
    }

    pub(super) fn stopped(&self) -> bool {
        self.0.load(Ordering::Acquire) == STOPPED
    }

    pub(super) fn outcome(&self) -> Option<EditOutcome> {
        match self.0.load(Ordering::Acquire) {
            COMMITTED => Some(EditOutcome::Committed),
            CANCELLED => Some(EditOutcome::Cancelled),
            TIMED_OUT => Some(EditOutcome::TimedOut),
            _ => None,
        }
    }
}

pub(super) struct Permit {
    workspace: Arc<Workspace>,
    generation: Option<Generation>,
    attached: mpsc::Receiver<()>,
}

impl Permit {
    pub(super) fn request(plan: &Request) -> Option<(Self, mpsc::Sender<()>)> {
        let Request::Isolated(shell, true) = plan else {
            return None;
        };
        if !matches!(shell.purpose, super::super::Purpose::Shell(_))
            || shell.command.requires_pipes()
            || !matches!(shell.cwd, super::Directory::Project(_))
            || shell.workspace.boundary.is_scratch_only_writes()
        {
            return None;
        }
        let (send, attached) = mpsc::channel();
        Some((
            Self {
                workspace: shell.workspace.clone(),
                generation: Generation::capture(&shell.workspace),
                attached,
            },
            send,
        ))
    }

    pub(super) fn hold(
        &self,
    ) -> io::Result<Option<std::sync::RwLockReadGuard<'_, Arc<[std::path::PathBuf]>>>> {
        self.generation.as_ref().map(Generation::hold).transpose()
    }

    // The owner separately pins the workspace, scratch and thread exclusions.
    // Project precedence in the mount plan must not shadow a protected root.
    pub(super) fn validate(&self) -> io::Result<()> {
        self.validate_paths(std::iter::empty())
    }

    fn validate_paths<'a>(&self, mut paths: impl Iterator<Item = &'a Path>) -> io::Result<()> {
        drop(self.hold()?);
        let root = &self.workspace.root;
        let boundary = &self.workspace.boundary;
        let snapshot = boundary.snapshot();
        snapshot.require_complete().map_err(io::Error::other)?;
        if boundary.is_scratch_only_writes()
            || snapshot.access(root) != Some(PathAccess::ReadWrite)
            || paths.any(|path| snapshot.access(&root.join(path)) != Some(PathAccess::ReadWrite))
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        for path in &boundary.read_only {
            if overlap(root, &normalized_root(path)?)? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        for region in snapshot.regions() {
            if region.access == PathAccess::ReadOnly && overlap(root, &region.root)? {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        Ok(())
    }

    fn wait_attached(&self, launch: &Launch, entry: &ChildEntry) -> io::Result<()> {
        let end = Instant::now() + ATTACH_TIMEOUT;
        let end = launch.deadline.map_or(end, |deadline| deadline.min(end));
        loop {
            launch.check()?;
            drop(entry.admit_publication()?);
            if launch.stop.stopped() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self
                .attached
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok(()) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }

    // Acquire only short-lived guards. No filesystem or transaction I/O
    // inside this function. Concurrent cancellation either wins here or
    // waits for the owner to report the actual outcome.
    pub(super) fn begin(&self, launch: &Launch, entry: &ChildEntry) -> io::Result<()> {
        let _generation = self.hold()?;
        let fence = launch.ledger.watch_fence();
        let _child = entry.admit_publication()?;
        let state = fence.borrow();
        let cancelled = launch.cancel.borrow();
        if *state != FenceState::Open
            || *cancelled
            || launch.cancel.has_changed().is_err()
            || launch.done.is_closed()
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if launch.deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(io::ErrorKind::TimedOut.into());
        }
        launch
            .stop
            .0
            .compare_exchange(RUNNING, COMMITTING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| io::ErrorKind::Interrupted)?;
        Ok(())
    }

    pub(super) fn publish(
        self,
        launch: &Launch,
        entry: &ChildEntry,
        edit: PendingEdit,
    ) -> io::Result<bool> {
        let denied = Cell::new(None);
        let admit = |result: io::Result<()>| {
            if let Err(ref error) = result {
                denied.set(match error.kind() {
                    io::ErrorKind::Interrupted => Some(CANCELLED),
                    io::ErrorKind::TimedOut => Some(TIMED_OUT),
                    _ => None,
                });
            }
            result
        };
        let result = (|| {
            admit(self.wait_attached(launch, entry))?;
            let _pins = self.workspace.pin()?;
            self.validate_paths(edit.relative_paths())?;
            edit.commit_with(
                || {
                    admit(launch.check().and_then(|()| {
                        if launch.stop.stopped() {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        drop(entry.admit_publication()?);
                        Ok(())
                    }))
                },
                || admit(self.begin(launch, entry)),
            )
        })();
        let control = &launch.stop.0;
        if let Some(state) = denied.get() {
            control.store(state, Ordering::Release);
            return Ok(false);
        }
        control.store(
            if result.is_ok() { COMMITTED } else { FAILED },
            Ordering::Release,
        );
        result.map(|()| true)
    }
}
