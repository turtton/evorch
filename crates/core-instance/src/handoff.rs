//! The shutdown-signal entry policy, the build identity and the Update probe's inheritance
//! preflight on Linux, and the entry classification and receipt shared with aarch64-darwin. The
//! exec, inspection and physical adoption were removed (todo 43 BI-3).
#[cfg(target_os = "linux")]
use crate::unsafe_path;
use crate::{ConfigIdentity, Instance};
#[cfg(target_os = "linux")]
use sha2::{Digest, Sha256};
#[cfg(target_os = "linux")]
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd},
        unix::fs::PermissionsExt,
    },
    path::Path,
};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[path = "handoff_darwin.rs"]
mod darwin;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use darwin::{BlockedShutdownSignals, preflight_exec};

#[path = "handoff_boot.rs"]
pub mod boot;
#[path = "handoff_entry.rs"]
pub mod entry;
#[path = "handoff_receipt.rs"]
pub mod receipt;

#[cfg(target_os = "linux")]
const SEALS: i32 = libc::F_SEAL_SEAL | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE;

pub use crate::HANDOFF_FORMAT_VERSION;

#[cfg(target_os = "linux")]
/// Establish the shutdown-signal policy before creating the first thread.
/// All later threads inherit this mask. Use only signalfd/sigwait, not handlers.
/// There is deliberately no Drop that unblocks signals.
pub struct BlockedShutdownSignals {
    _private: (),
}
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
pub enum ShutdownSignal {
    Interrupt,
    Terminate,
}
#[cfg(target_os = "linux")]
pub struct ShutdownInbox(File);
#[cfg(target_os = "linux")]
impl BlockedShutdownSignals {
    pub fn at_entry() -> io::Result<Self> {
        if crate::platform::linux::thread_count()? != 1 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "block shutdown signals before creating threads",
            ));
        }
        let mut mask = mask_now()?;
        unsafe {
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
        }
        set_mask(&mask)?;
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = libc::SIG_DFL;
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
        }
        for signal in [libc::SIGINT, libc::SIGTERM] {
            cvt(unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) })?;
        }
        Ok(Self { _private: () })
    }
    /// The FD itself is CLOEXEC. The mask stays blocked.
    pub fn inbox(&self) -> io::Result<ShutdownInbox> {
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGTERM);
        }
        let fd = cvt(unsafe { libc::signalfd(-1, &mask, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK) })?;
        Ok(ShutdownInbox(unsafe { File::from_raw_fd(fd) }))
    }
}
#[cfg(target_os = "linux")]
impl AsRawFd for ShutdownInbox {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0.as_raw_fd()
    }
}
#[cfg(target_os = "linux")]
impl AsFd for ShutdownInbox {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}
#[cfg(target_os = "linux")]
impl ShutdownInbox {
    /// Allocation-free, non-consuming check for a pending signal.
    pub fn is_pending(&self) -> io::Result<bool> {
        let mut fd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = cvt(unsafe { libc::poll(&mut fd, 1, 0) })?;
        Ok(ready != 0)
    }

    pub fn read_pending(&self) -> io::Result<Vec<ShutdownSignal>> {
        let mut pending = Vec::new();
        // Bound a read even under a continuous signal flood. Standard signals
        // coalesce; any remaining pending signal keeps signalfd readable.
        for _ in 0..2 {
            let mut info: libc::signalfd_siginfo = unsafe { std::mem::zeroed() };
            let n = unsafe {
                libc::read(
                    self.0.as_raw_fd(),
                    (&mut info as *mut libc::signalfd_siginfo).cast(),
                    std::mem::size_of_val(&info),
                )
            };
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::WouldBlock {
                    return Ok(pending);
                }
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if n as usize != std::mem::size_of_val(&info) {
                return Err(unsafe_path());
            }
            match info.ssi_signo as i32 {
                libc::SIGINT => pending.push(ShutdownSignal::Interrupt),
                libc::SIGTERM => pending.push(ShutdownSignal::Terminate),
                _ => return Err(unsafe_path()),
            }
        }
        Ok(pending)
    }
}

impl Instance {
    pub fn config_identity(&self) -> &ConfigIdentity {
        &self.config
    }
}

#[cfg(target_os = "linux")]
pub fn running_elf_identity() -> io::Result<String> {
    elf_identity(Path::new("/proc/self/exe"))
}
#[cfg(target_os = "linux")]
pub fn elf_identity(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    if &magic != b"\x7fELF" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not an ELF executable",
        ));
    }
    let mut hash = Sha256::new();
    hash.update(magic);
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(format!("sha256:{:x}", hash.finalize()))
}
#[cfg(target_os = "linux")]
/// Preflight the fallback resources without changing flags. The Update probe runs
/// it (`HandoffTarget::probe_within`); nothing clears CLOEXEC afterwards (the exec
/// was removed in todo 43 BI-3).
pub fn preflight_exec() -> io::Result<()> {
    let check = || {
        crate::platform::linux::descriptors()?;
        let file = seal_bytes(&[])?;
        // Never clear CLOEXEC during preflight: concurrent cold/tool spawns
        // must not inherit even this temporary capability-check descriptor.
        set_flags(file.as_raw_fd(), libc::FD_CLOEXEC)
    };
    check().map_err(|e| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            format!("cannot guarantee handoff FD inheritance: {e}"),
        )
    })
}
#[cfg(target_os = "linux")]
fn seal_bytes(data: &[u8]) -> io::Result<File> {
    let fd = cvt(unsafe {
        libc::memfd_create(
            c"evorch-handoff".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    })?;
    let mut f = unsafe { File::from_raw_fd(fd) };
    f.set_permissions(fs::Permissions::from_mode(0o600))?;
    f.write_all(data)?;
    cvt(unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, SEALS) })?;
    Ok(f)
}
#[cfg(target_os = "linux")]
fn cvt(value: i32) -> io::Result<i32> {
    if value < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}
#[cfg(target_os = "linux")]
fn set_flags(fd: i32, flags: i32) -> io::Result<()> {
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFD, flags) }).map(|_| ())
}
#[cfg(target_os = "linux")]
fn mask_now() -> io::Result<libc::sigset_t> {
    let mut set = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut set) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(set)
}
#[cfg(target_os = "linux")]
fn set_mask(mask: &libc::sigset_t) -> io::Result<()> {
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok(())
}
