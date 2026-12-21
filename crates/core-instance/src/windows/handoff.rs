//! An incoming Core is inert until the predecessor both commits and exits.
//! The lifetime file is never reopened for ownership. A duplicate stays
//! live throughout the transfer, including the interval before Ready.
use super::{HANDOFF_FORMAT_VERSION, HandoffRecord, TICKET_LIMIT, boot};
use crate::{ConfigIdentity, InheritedHandoffProof, Instance, running_build_identity, unsafe_path};
use std::{
    ffi::OsString,
    fs::File,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr::{null, null_mut},
};
use windows_sys::Win32::{
    Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::SYNCHRONIZE,
    System::Threading::{
        EVENT_MODIFY_STATE, GetCurrentProcess, GetExitCodeProcess, SetEvent, TerminateProcess,
        WaitForSingleObject,
    },
};
#[path = "console.rs"]
mod console;
#[cfg(test)]
#[path = "mapping_tests.rs"]
mod mapping_tests;
#[path = "selection.rs"]
mod selection;
pub use selection::PinnedImage;
#[path = "ticket.rs"]
mod ticket;
#[path = "transfer.rs"]
mod transfer;
pub use crate::windows::image::pin_running_image;
pub use console::{BlockedShutdownSignals, Console, ShutdownInbox};
use ticket::Ticket;
pub(super) use transfer::process_start;
use transfer::*;

pub struct HandoffEntry {
    lifetime: File,
    record: HandoffRecord,
    predecessor_build: String,
    // Keep a monitor from receipt of the immutable ticket until physical
    // adoption is protected by the shared bootstrap's monitor.
    _deadline: boot::PhysicalAdoptDeadline,
}

impl HandoffEntry {
    /// # Safety
    /// Call only at process entry, before any other use of inherited handles.
    /// An error is terminal and must never be treated as a cold launch.
    pub unsafe fn inspect(lifetime: i32, mapping: i32) -> io::Result<Self> {
        if lifetime == mapping {
            return Err(unsafe_path());
        }
        // SAFETY: the caller transfers unique ownership of the inherited
        // handles. Each is claimed once and made non-inheritable immediately.
        let (lifetime, ticket, parent, release, accepted) = unsafe {
            let file = File::from(inherited(lifetime)?);
            let ticket = Ticket::read(inherited(mapping)?)?;
            let parent = inherited(ticket.parent)?;
            let release = inherited(ticket.release)?;
            let accepted = inherited(ticket.accepted)?;
            (file, ticket, parent, release, accepted)
        };
        let deadline = ticket.record.boot_deadline;
        let monitor = boot::PhysicalAdoptDeadline::start(deadline)?;
        windows_security::validate_private_file(&lifetime)?;
        if windows_security::identity(&lifetime)? != ticket.lifetime
            || ticket.record.successor_build != running_build_identity()?
            || windows_security::startup::granted_access(&release)? != SYNCHRONIZE
            || windows_security::startup::granted_access(&accepted)? != EVENT_MODIFY_STATE
        {
            return Err(unsafe_path());
        }
        let predecessor = verify_parent(&parent, &ticket)?;
        if predecessor.build() != ticket.predecessor_build {
            return Err(unsafe_path());
        }
        // SAFETY: the parent must still be alive to receive this ACK.
        // The release event is only signalled by its irrevocable exit path.
        unsafe {
            if WaitForSingleObject(release.as_raw_handle(), 0) != WAIT_TIMEOUT
                || WaitForSingleObject(parent.as_raw_handle(), 0) != WAIT_TIMEOUT
                || SetEvent(accepted.as_raw_handle()) == 0
            {
                return Err(unsafe_path());
            }
        }
        wait_first(&[parent.as_raw_handle()], deadline)?;
        let mut status = 1;
        // SAFETY: process termination makes its exit status final. A dead
        // parent alone (including exit 0) is never authorization to resume.
        unsafe {
            if GetExitCodeProcess(parent.as_raw_handle(), &mut status) == 0
                || status != 0
                || WaitForSingleObject(release.as_raw_handle(), 0) != WAIT_OBJECT_0
            {
                return Err(unsafe_path());
            }
        }
        Ok(Self {
            lifetime,
            record: ticket.record,
            predecessor_build: predecessor.build().to_owned(),
            _deadline: monitor,
        })
    }
    pub fn record(&self) -> &HandoffRecord {
        &self.record
    }
}

impl Instance {
    pub fn adopt_handoff(
        config: &ConfigIdentity,
        ipc_parent: &Path,
        entry: HandoffEntry,
    ) -> io::Result<(Self, InheritedHandoffProof)> {
        let record = entry.record;
        record.validate()?;
        if record.config_identity != config.identity()
            || record.successor_build != running_build_identity()?
        {
            return Err(unsafe_path());
        }
        crate::windows::validate_lock(&entry.lifetime, &config.lifetime_path())?;
        let socket = config.socket(ipc_parent)?;
        let proof = InheritedHandoffProof::new(
            record.restart_id,
            record.config_identity,
            record.successor_epoch,
            record.nonce_hash,
            record.successor_build,
        )
        .with_predecessor(entry.predecessor_build);
        Ok((
            Self {
                identity: config.identity().to_owned(),
                config: config.clone(),
                socket,
                _lifetime: entry.lifetime,
                cold_proof: None,
            },
            proof,
        ))
    }

    /// The child may inspect the ticket and wait, but cannot open storage,
    /// publish an endpoint or run any business work at this stage.
    pub fn prepare_exec_handoff<'a>(
        &'a self,
        signals: &'a BlockedShutdownSignals,
        path: &Path,
        args: &[OsString],
        record: HandoffRecord,
    ) -> io::Result<PreparedExec<'a>> {
        self.prepare_pinned_handoff(signals, &PinnedImage::current(path)?, args, record)
    }

    pub fn prepare_pinned_handoff<'a>(
        &'a self,
        signals: &'a BlockedShutdownSignals,
        image: &PinnedImage,
        args: &[OsString],
        record: HandoffRecord,
    ) -> io::Result<PreparedExec<'a>> {
        record.validate()?;
        if record.config_identity != self.identity
            || record.successor_build != image.build()
            || args.iter().any(|arg| {
                let arg = arg.as_encoded_bytes();
                arg.starts_with(b"--launch-fd")
                    || arg.starts_with(b"--handoff-")
                    || arg.starts_with(b"--describe-handoff")
            })
        {
            return Err(unsafe_path());
        }
        let path = image.path();
        image.revalidate(path)?;
        let (predecessor_image, successor_image) = image.ids();
        crate::windows::validate_lock(&self._lifetime, &self.config.lifetime_path())?;
        let release = event()?;
        let accepted = event()?;
        let deadline = record.boot_deadline;
        let process = {
            let lifetime = duplicate(self._lifetime.as_raw_handle(), 0)?;
            // SAFETY: the pseudo handle denotes the current process. The child
            // cannot terminate, modify or duplicate handles from the parent.
            let current = unsafe { GetCurrentProcess() };
            let parent = duplicate(current, image.parent_rights())?;
            let wait = duplicate(release.as_raw_handle(), SYNCHRONIZE)?;
            let ack = duplicate(accepted.as_raw_handle(), EVENT_MODIFY_STATE)?;
            let ticket = Ticket {
                version: HANDOFF_FORMAT_VERSION,
                record,
                lifetime: windows_security::identity(&self._lifetime)?,
                predecessor_build: running_build_identity()?,
                predecessor_image,
                successor_image,
                parent_pid: std::process::id(),
                parent_started: process_start(current)?,
                parent: number(&parent)?,
                release: number(&wait)?,
                accepted: number(&ack)?,
            }
            .seal()?;
            let mut argv = args.to_owned();
            argv.extend([
                "--handoff-lifetime-fd".into(),
                number(&lifetime)?.to_string().into(),
                "--handoff-ticket-fd".into(),
                number(&ticket)?.to_string().into(),
            ]);
            launch(path, &argv, &[&lifetime, &ticket, &parent, &wait, &ack])?
        };
        let prepared = PreparedExec {
            _instance: self,
            signals,
            release,
            process,
            _pins: image.clone(),
            deadline,
        };
        let handles = [prepared.process.as_raw_handle(), accepted.as_raw_handle()];
        if wait_first(&handles, deadline)? != 1 {
            return Err(io::Error::other("successor rejected physical handoff"));
        }
        Ok(prepared)
    }
}

/// Successful transfer replaces this process. Every returning path owns an
/// uncommitted child, which is retired before the predecessor can continue.
pub struct PreparedExec<'a> {
    _instance: &'a Instance,
    signals: &'a BlockedShutdownSignals,
    release: OwnedHandle,
    process: OwnedHandle,
    _pins: PinnedImage,
    deadline: boot::BootDeadline,
}
impl PreparedExec<'_> {
    /// # Safety
    /// Call only after all producers are fenced, the writer is quiescent
    /// and the runtime has irrevocably committed its armed transaction.
    pub unsafe fn raw_exec_under_latch(&mut self) -> io::Error {
        // SAFETY: both handles are owned until process termination. There
        // are no allocations, async waits or destructors under this latch.
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), 0) != WAIT_TIMEOUT
                || !self
                    .deadline
                    .elapsed()
                    .is_ok_and(|elapsed| elapsed.as_secs() < boot::BOOT_TIMEOUT_SECS)
                || !self.signals.commit()
            {
                return io::ErrorKind::Interrupted.into();
            }
            if SetEvent(self.release.as_raw_handle()) == 0 {
                return io::Error::last_os_error();
            }
            // The successor also checks this exit code. After signalling the
            // commit, never return through user code or a normal Runtime drop.
            windows_security::job::exit_immediately(0)
        }
    }
    #[cfg(feature = "recovery-test-support")]
    pub fn child_exited_for_test(&self) -> bool {
        // SAFETY: this guard owns the process handle through the status check.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
    pub fn restore_failed_exec(&mut self) -> io::Result<()> {
        self.retire()
    }
    fn retire(&mut self) -> io::Result<()> {
        // SAFETY: this is the original child process handle from CreateProcess,
        // never a PID lookup. It has not been authorized to become active.
        unsafe {
            if WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_OBJECT_0 {
                return Ok(());
            }
            TerminateProcess(self.process.as_raw_handle(), 70);
            if WaitForSingleObject(self.process.as_raw_handle(), 5000) != WAIT_OBJECT_0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        Ok(())
    }
}
impl Drop for PreparedExec<'_> {
    fn drop(&mut self) {
        let _ = self.retire();
    }
}
