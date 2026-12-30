//! Config-scoped discovery and launch -> lifetime locking. No runtime, DB or GUI.
//! Ownership locks are released only by close; lock files are never unlinked.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub mod handoff;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{
    CoreChild, CoreExecutable, PipeListener, bind_private_socket, connect_pipe,
    create_private_file, open_private_file, validate_endpoint_path, validate_socket,
};
#[cfg(windows)]
use windows::{lock, probe_shared};

#[cfg(unix)]
use rustix::fs::{FlockOperation, OFlags, flock};
#[cfg(unix)]
use sha2::{Digest, Sha256};
mod cold_boot_proof;
mod handoff_proof;
#[cfg(unix)]
pub mod log_file;
pub mod platform;
pub use cold_boot_proof::ColdBootProof;
pub use handoff_proof::InheritedHandoffProof;

/// Owner-free planned handoff. Older tickets are rejected before adoption. Defined on every
/// platform: restart records carry it even where the handoff itself (Linux and aarch64-darwin
/// only) cannot run.
pub const HANDOFF_FORMAT_VERSION: u32 = 2;

/// The running build's identity, `sha256:<hex>` of the running image: on Linux the ELF behind
/// `/proc/self/exe`, on aarch64-darwin the Mach-O pinned at entry (ADR 0054 D1, "Build
/// identity"). A clean seal and a cold boot proof name the build with it.
#[cfg(target_os = "linux")]
pub fn running_build_identity() -> std::io::Result<String> {
    handoff::running_elf_identity()
}
/// The aarch64-darwin variant of the function above.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn running_build_identity() -> std::io::Result<String> {
    platform::darwin::image::running().map(|image| image.identity().to_owned())
}

/// Synthetic physical evidence for recovery tests only. Never enabled by default.
#[cfg(feature = "recovery-test-support")]
pub mod test_support {
    use super::InheritedHandoffProof;
    pub fn inherited_handoff_proof(
        restart_id: String,
        config_identity: String,
        successor_epoch: u64,
        nonce_hash: String,
        successor_build: String,
    ) -> InheritedHandoffProof {
        InheritedHandoffProof::new(
            restart_id,
            config_identity,
            successor_epoch,
            nonce_hash,
            successor_build,
        )
    }
}

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::{
    fd::{AsRawFd, BorrowedFd, FromRawFd},
    unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        process::CommandExt,
    },
};
#[cfg(any(unix, test))]
use std::process::Command;
#[cfg(unix)]
use std::{fs::OpenOptions, process::Child};

#[derive(Debug, thiserror::Error)]
pub enum InstanceError {
    #[error("evorch-core is already running (or starting) for this config directory")]
    AlreadyRunning,
    #[error(transparent)]
    Io(#[from] io::Error),
}
const UNSAFE_PATH: &str = "unsafe core IPC path";
/// A refusal that is not about a filesystem path (an inherited descriptor, a ticket, a record).
fn unsafe_path() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, UNSAFE_PATH)
}
/// A refused path, naming the failed `check` and what was `observed` (empty, or starting with a
/// space). Diagnostic text only: the caller has already decided.
fn rejected_path(check: &str, path: &Path, observed: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{UNSAFE_PATH} (check={check} path={path:?}{observed})"),
    )
}
/// The names of the checks that failed, joined by `,`; `None` when all passed.
#[cfg(unix)]
fn failed_checks(checks: &[(&str, bool)]) -> Option<String> {
    let failed: Vec<_> = checks
        .iter()
        .filter_map(|&(name, failed)| failed.then_some(name))
        .collect();
    (!failed.is_empty()).then(|| failed.join(","))
}
#[cfg(unix)]
fn type_name(file_type: fs::FileType) -> &'static str {
    if file_type.is_symlink() {
        "symlink"
    } else if file_type.is_dir() {
        "directory"
    } else if file_type.is_file() {
        "file"
    } else if file_type.is_socket() {
        "socket"
    } else if file_type.is_fifo() {
        "fifo"
    } else {
        "other"
    }
}
/// A private object: owned by `owner`, not a symlink, exactly 0700 (directory) or 0600.
#[cfg(unix)]
fn check_private(path: &Path, m: &fs::Metadata, directory: bool, owner: u32) -> io::Result<()> {
    let mode = if directory { 0o700 } else { 0o600 };
    let symlink = m.file_type().is_symlink();
    let Some(failed) = failed_checks(&[
        ("owner", m.uid() != owner),
        ("symlink", symlink),
        ("not-a-directory", directory && !m.is_dir()),
        ("mode", m.mode() & 0o7777 != mode),
    ]) else {
        return Ok(());
    };
    Err(rejected_path(
        &failed,
        path,
        format_args!(
            " expected_uid={owner} actual_uid={} type={} symlink={symlink} \
             expected_mode={mode:04o} actual_mode={:04o}",
            m.uid(),
            type_name(m.file_type()),
            m.mode() & 0o7777,
        ),
    ))
}
/// A directory owned by `owner` that neither its group nor others can write.
#[cfg(unix)]
fn check_unshared_directory(path: &Path, m: &fs::Metadata, owner: u32) -> io::Result<()> {
    let Some(failed) = failed_checks(&[
        ("not-a-directory", !m.is_dir()),
        ("owner", m.uid() != owner),
        ("group-or-other-writable", m.mode() & 0o022 != 0),
    ]) else {
        return Ok(());
    };
    Err(rejected_path(
        &failed,
        path,
        format_args!(
            " expected_uid={owner} actual_uid={} type={} \
             expected_mode=no-group-or-other-write actual_mode={:04o}",
            m.uid(),
            type_name(m.file_type()),
            m.mode() & 0o7777,
        ),
    ))
}
#[cfg(unix)]
fn check_meta(path: &Path, m: &fs::Metadata, directory: bool) -> io::Result<()> {
    check_private(path, m, directory, rustix::process::geteuid().as_raw())
}
#[cfg(unix)]
fn check(path: &Path, directory: bool) -> io::Result<()> {
    check_meta(path, &fs::symlink_metadata(path)?, directory)
}
#[cfg(unix)]
fn regular(file: &File, path: &Path) -> io::Result<()> {
    let m = file.metadata()?;
    check_meta(path, &m, false)?;
    let p = fs::symlink_metadata(path)?;
    if let Some(failed) = failed_checks(&[
        ("not-a-regular-file", !m.is_file()),
        ("link-count", m.nlink() != 1),
        ("replaced", m.dev() != p.dev() || m.ino() != p.ino()),
    ]) {
        return Err(rejected_path(
            &failed,
            path,
            format_args!(
                " type={} expected_links=1 actual_links={} open_dev_ino={}:{} path_dev_ino={}:{}",
                type_name(m.file_type()),
                m.nlink(),
                m.dev(),
                m.ino(),
                p.dev(),
                p.ino(),
            ),
        ));
    }
    Ok(())
}
#[cfg(unix)]
fn lock(path: &Path) -> Result<File, InstanceError> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32)
        .open(path)?;
    regular(&f, path)?;
    flock(&f, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
        if e == rustix::io::Errno::WOULDBLOCK {
            InstanceError::AlreadyRunning
        } else {
            InstanceError::Io(e.into())
        }
    })?;
    Ok(f)
}

#[derive(Debug, Clone)]
pub struct ConfigIdentity {
    config: PathBuf,
    // Refuse directory rename or replacement while any guard can use this path.
    #[cfg(windows)]
    _directory: std::sync::Arc<File>,
    identity: String,
}
impl ConfigIdentity {
    pub fn new(config: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        fs::create_dir_all(config)?;
        #[cfg(windows)]
        windows::create_config(config)?;
        Self::existing(config)
    }

    /// The identity of an existing directory, which must be as private as a core demands.
    fn existing(config: &Path) -> io::Result<Self> {
        #[cfg(windows)]
        let (config, directory, identity) = windows::existing_config(config)?;
        #[cfg(unix)]
        let config = existing_config(config)?;
        #[cfg(unix)]
        let identity = format!("{:x}", Sha256::digest(config.as_os_str().as_bytes()));
        Ok(Self {
            config,
            identity,
            #[cfg(windows)]
            _directory: std::sync::Arc::new(directory),
        })
    }
    pub fn config_dir(&self) -> &Path {
        &self.config
    }
    pub fn identity(&self) -> &str {
        &self.identity
    }
    #[cfg(unix)]
    pub fn socket(&self, parent: &Path) -> io::Result<PathBuf> {
        self.socket_in(&private_runtime_directory(parent)?)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "core IPC parent is too long")
            })
    }
    /// The socket in `dir`, unless its path would not fit in `sun_path`.
    #[cfg(unix)]
    fn socket_in(&self, dir: &Path) -> Option<PathBuf> {
        let socket = dir.join(format!("{}.sock", &self.identity[..32]));
        (socket.as_os_str().as_bytes().len() < 104).then_some(socket)
    }
    /// The socket below `runtime`, or below `fallback` when there is no runtime directory
    /// or it is too deep to hold a socket name (as a runtime directory placed in macOS's
    /// per-user temporary directory is).
    #[cfg(unix)]
    pub fn socket_with_runtime_dir(
        &self,
        runtime: Option<&Path>,
        fallback: &Path,
    ) -> io::Result<PathBuf> {
        if runtime.is_some() {
            let dir = private_runtime_directory(&runtime_parent(runtime, fallback)?)?;
            if let Some(socket) = self.socket_in(&dir) {
                return Ok(socket);
            }
        }
        self.socket(fallback)
    }
    #[cfg(unix)]
    pub fn default_socket(&self) -> io::Result<PathBuf> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        self.socket_with_runtime_dir(runtime.as_deref(), Path::new("/tmp"))
    }
    /// Reserved workspace identity. Only the empty leaf can be mounted.
    #[cfg(unix)]
    pub fn support_workspace_path(&self) -> io::Result<PathBuf> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        let parent = runtime_parent(runtime.as_deref(), Path::new("/tmp"))?;
        Ok(private_runtime_directory(&parent)?
            .join(&self.identity)
            .join("support-workspace"))
    }

    fn launch_path(&self) -> PathBuf {
        self.config.join(".evorch-core.launch")
    }
    fn lifetime_path(&self) -> PathBuf {
        self.config.join(".evorch-core.lock")
    }
    pub fn record_path(&self) -> PathBuf {
        self.config.join(".evorch-core.endpoint")
    }
    /// Bounded hint, never evidence of a live owner. Corrupt/old formats are
    /// ignored; unsafe filesystem objects are not followed.
    pub fn read_record(&self) -> io::Result<Option<EndpointRecord>> {
        let p = self.record_path();
        #[cfg(unix)]
        let f = match OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32)
            .open(&p)
        {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        #[cfg(unix)]
        regular(&f, &p)?;
        #[cfg(windows)]
        let f = match windows::open_record(&p) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        #[cfg(windows)]
        windows_security::validate_private_file(&f)?;
        let mut data = Vec::new();
        f.take(8193).read_to_end(&mut data)?;
        if data.len() > 8192 {
            return Ok(None);
        }
        let Ok(r) = serde_json::from_slice::<EndpointRecord>(&data) else {
            return Ok(None);
        };
        if r.identity != self.identity || r.epoch == 0 {
            return Ok(None);
        }
        #[cfg(windows)]
        if windows::pipe_identity(&r.socket) != Some(self.identity.as_str()) {
            return Err(rejected_path(
                "record-pipe-of-another-config",
                &r.socket,
                format_args!(" expected_identity={}", self.identity),
            ));
        }
        #[cfg(unix)]
        {
            let expected = format!("{}.sock", &self.identity[..32]);
            let directory = format!("evorch-core-{}", rustix::process::geteuid().as_raw());
            if let Some(failed) = failed_checks(&[
                ("record-socket-not-absolute", !r.socket.is_absolute()),
                (
                    "record-socket-name",
                    r.socket.file_name() != Some(std::ffi::OsStr::new(&expected)),
                ),
                (
                    "record-socket-parent-name",
                    r.socket.parent().and_then(Path::file_name)
                        != Some(std::ffi::OsStr::new(&directory)),
                ),
                (
                    "record-socket-parent-dir-component",
                    r.socket
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir)),
                ),
            ]) {
                return Err(rejected_path(
                    &failed,
                    &r.socket,
                    format_args!(" expected_name={expected} expected_parent_name={directory}"),
                ));
            }
        }
        Ok(Some(r))
    }
}
/// Refuse symlinked/untrusted socket directories even for a saved endpoint.
#[cfg(unix)]
pub fn validate_endpoint_path(path: &Path) -> io::Result<()> {
    if let Some(failed) = failed_checks(&[
        ("not-absolute", !path.is_absolute()),
        (
            "parent-dir-component",
            path.components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
        ),
    ]) {
        return Err(rejected_path(&failed, path, ""));
    }
    let parent = path
        .parent()
        .ok_or_else(|| rejected_path("no-parent", path, ""))?;
    check(parent, true)?;
    let canonical = fs::canonicalize(parent)?;
    if canonical != parent {
        return Err(rejected_path(
            "parent-not-canonical",
            path,
            format_args!(" given_parent={parent:?} canonical_parent={canonical:?}"),
        ));
    }
    Ok(())
}
#[cfg(unix)]
pub fn validate_socket(path: &Path) -> io::Result<()> {
    validate_endpoint_path(path)?;
    check(path, false)?;
    let file_type = fs::symlink_metadata(path)?.file_type();
    if !file_type.is_socket() {
        return Err(rejected_path(
            "not-a-socket",
            path,
            format_args!(" type={}", type_name(file_type)),
        ));
    }
    Ok(())
}

/// Listen on a Unix socket at `path` whose file is 0600 from the moment it exists.
///
/// bind(2) creates the socket file with a mode masked by the umask, so binding
/// and then chmod-ing leaves a window in which the file is wider (0755 under the
/// usual umask) at its public path. A peer that connects in that window refuses
/// it as an unsafe path ([`validate_socket`]). The umask is process-wide and not
/// safe to change while other threads create files, so the socket's own mode is
/// narrowed before bind instead, which bind then uses. Like a plain bind, this
/// fails if `path` already exists.
#[cfg(unix)]
pub fn bind_private_socket(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    let listener = bind_owner_only(path)?;
    // A umask that also clears owner bits still narrows the mode: widen it back
    // to 0600 (never beyond), as the socket's peers require exactly that.
    if fs::symlink_metadata(path)?.mode() & 0o7777 != 0o600 {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(listener)
}

/// socket, fchmod 0600, bind, listen: on Linux the file is created with the
/// socket's mode (masked by the umask), so it never appears wider than 0600.
#[cfg(target_os = "linux")]
fn bind_owner_only(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
    let socket = rustix::net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    )?;
    rustix::fs::fchmod(&socket, rustix::fs::Mode::from_raw_mode(0o600))?;
    rustix::net::bind(&socket, &SocketAddrUnix::new(path)?)?;
    // As std's UnixListener::bind on Linux: the system's maximum backlog.
    rustix::net::listen(&socket, -1)?;
    Ok(std::os::unix::net::UnixListener::from(socket))
}

/// Elsewhere bind(2) ignores the socket's own mode (and fchmod on a socket
/// fails), so the file is narrowed after bind, as before.
#[cfg(all(unix, not(target_os = "linux")))]
fn bind_owner_only(path: &Path) -> io::Result<std::os::unix::net::UnixListener> {
    std::os::unix::net::UnixListener::bind(path)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointRecord {
    pub identity: String,
    pub socket: PathBuf,
    pub epoch: u64,
}

/// Exclusive election, held from the second connection check through ready.
/// No Clone: release is close, NEVER LOCK_UN (the child shares this OFD).
pub struct LaunchGuard {
    config: ConfigIdentity,
    file: File,
}
impl LaunchGuard {
    pub fn acquire(config: &ConfigIdentity) -> Result<Self, InstanceError> {
        Ok(Self {
            config: config.clone(),
            file: lock(&config.launch_path())?,
        })
    }
    pub fn config(&self) -> &ConfigIdentity {
        &self.config
    }
    /// The temporary lifetime FD is closed before returning, before any spawn.
    pub fn lifetime_available(&self) -> Result<bool, InstanceError> {
        Self::lifetime_available_from_probe(lock(&self.config.lifetime_path()))
    }
    fn lifetime_available_from_probe(
        probe: Result<File, InstanceError>,
    ) -> Result<bool, InstanceError> {
        match probe {
            Ok(f) => {
                // An unrelated child can keep this OFD open between fork and exec.
                // Unlike an ownership lock, this probe must release before we spawn.
                #[cfg(windows)]
                drop(f);
                #[cfg(unix)]
                flock(&f, FlockOperation::Unlock).map_err(io::Error::from)?;
                Ok(true)
            }
            Err(InstanceError::AlreadyRunning) => Ok(false),
            Err(e) => Err(e),
        }
    }
    /// Only the forked child clears CLOEXEC. Concurrent tool/CEF/shell spawns
    /// in the parent cannot leak the lock.
    #[cfg(unix)]
    pub fn spawn(&self, mut command: Command) -> io::Result<Child> {
        let fd = self.file.as_raw_fd();
        command.arg("--launch-fd").arg(fd.to_string());
        // SAFETY: only async-signal-safe fcntl; self keeps fd alive through exec.
        unsafe {
            command.pre_exec(move || {
                rustix::io::fcntl_setfd(BorrowedFd::borrow_raw(fd), rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        command.spawn()
    }
    /// Refuses an inherited `--launch-fd` that is not open. Call first at entry, before the
    /// process opens any descriptor of its own (the signal observer's kqueue, the pinned
    /// image): a number the launcher's exec closed would otherwise be reused by one of them,
    /// and [`LaunchGuard::adopt`] would then take ownership of that descriptor and close it.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn inherited_at_entry(fd: i32) -> io::Result<()> {
        if fd < 3 {
            return Err(unsafe_path());
        }
        // SAFETY: queries the raw number without borrowing it, so a closed one is no borrow.
        if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
            let error = io::Error::last_os_error();
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("--launch-fd {fd} is not an open descriptor at entry: {error}"),
            ));
        }
        Ok(())
    }
    /// Adopt without reopening/reflocking; restore CLOEXEC before other work.
    ///
    /// # Safety
    /// fd must be an exclusively owned, valid inherited descriptor, not owned
    /// by any Rust object. Call at process entry before starting other threads.
    #[cfg(unix)]
    pub unsafe fn adopt(config: &ConfigIdentity, fd: i32) -> io::Result<Self> {
        if fd < 3 {
            return Err(unsafe_path());
        }
        // Check existence before constructing an OwnedFd from untrusted CLI input.
        #[cfg(target_os = "linux")]
        fs::metadata(format!("/proc/self/fd/{fd}"))?;
        // SAFETY: only queried; nothing takes ownership before the check passes.
        #[cfg(not(target_os = "linux"))]
        rustix::io::fcntl_getfd(unsafe { BorrowedFd::borrow_raw(fd) })?;
        // SAFETY: caller transfers exclusive ownership.
        let file = unsafe { File::from_raw_fd(fd) };
        rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::CLOEXEC)?;
        regular(&file, &config.launch_path())?;
        if !rustix::fs::fcntl_getfl(&file)?.contains(OFlags::RDWR) {
            return Err(unsafe_path());
        }
        // Linux reports locks of this OFD, not just locks of some reused PID.
        #[cfg(target_os = "linux")]
        if !platform::linux::holds_flock_write(fd)? {
            return Err(unsafe_path());
        }
        // Without fdinfo, lock through this description again: a description that
        // already holds the exclusive lock keeps it, and one that does not cannot take
        // it while the launcher's description holds it.
        #[cfg(not(target_os = "linux"))]
        flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(|_| unsafe_path())?;
        Ok(Self {
            config: config.clone(),
            file,
        })
    }
}

pub struct Instance {
    pub identity: String,
    pub socket: PathBuf,
    config: ConfigIdentity,
    _lifetime: File,
    #[cfg_attr(
        not(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64"))),
        allow(dead_code)
    )]
    cold_proof: Option<std::sync::OnceLock<()>>,
}
impl Instance {
    /// Guard is a capability: no lifetime acquisition without launch.
    pub fn acquire(launch: &LaunchGuard, ipc_parent: &Path) -> Result<Self, InstanceError> {
        let config = launch.config.clone();
        let lifetime = lock(&config.lifetime_path())?;
        #[cfg(unix)]
        let socket = config.socket(ipc_parent)?;
        // A pipe name has no parent directory; each generation listens on its own.
        #[cfg(windows)]
        let socket = {
            let _ = ipc_parent;
            windows::generation_socket(&config.identity)
        };
        // A previous owner may have used another XDG_RUNTIME_DIR.
        #[cfg(unix)]
        if let Some(record) = config.read_record()? {
            reap_socket(&record.socket)?;
        }
        #[cfg(unix)]
        reap_socket(&socket)?;
        Ok(Self {
            identity: config.identity.clone(),
            socket,
            config,
            _lifetime: lifetime,
            cold_proof: Some(std::sync::OnceLock::new()),
        })
    }
    #[cfg(unix)]
    pub fn acquire_with_runtime_dir(
        launch: &LaunchGuard,
        runtime: Option<&Path>,
        fallback: &Path,
    ) -> Result<Self, InstanceError> {
        let socket = launch.config.socket_with_runtime_dir(runtime, fallback)?;
        let parent = socket
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| rejected_path("no-grandparent", &socket, ""))?;
        Self::acquire(launch, parent)
    }
    #[cfg(unix)]
    pub fn acquire_default(launch: &LaunchGuard) -> Result<Self, InstanceError> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
        Self::acquire_with_runtime_dir(launch, runtime.as_deref(), Path::new("/tmp"))
    }
    #[cfg(unix)]
    pub fn bind(&self) -> io::Result<std::os::unix::net::UnixListener> {
        bind_private_socket(&self.socket)
    }
    /// Publish only after listener bind. Atomic rename prevents partial hints.
    pub fn publish(&self, epoch: u64) -> io::Result<()> {
        if epoch == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero epoch"));
        }
        validate_socket(&self.socket)?;
        #[cfg(unix)]
        let mut tmp = tempfile::NamedTempFile::new_in(&self.config.config)?;
        #[cfg(windows)]
        let mut tmp = windows::temporary_record(&self.config.config)?;
        #[cfg(unix)]
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        let r = EndpointRecord {
            identity: self.identity.clone(),
            socket: self.socket.clone(),
            epoch,
        };
        tmp.write_all(&serde_json::to_vec(&r)?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.config.record_path())
            .map_err(|e| e.error)?;
        Ok(())
    }
}
#[cfg(unix)]
fn reap_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            validate_socket(path)?;
            fs::remove_file(path)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}
impl Drop for Instance {
    fn drop(&mut self) {
        #[cfg(windows)]
        let _ = fs::remove_file(self.config.record_path());
        #[cfg(unix)]
        if validate_socket(&self.socket).is_ok() {
            let _ = fs::remove_file(&self.socket);
        }
    }
}

/// Exclusion of a core over one config directory, for offline maintenance that must be
/// sure no core runs or starts. It holds the launch and the lifetime lock of the directory
/// (in the order a starting core takes them) until it is dropped; a core that tries to
/// start meanwhile is refused as already running.
///
/// It does not discover a core by endpoint or process: the locks are the proof. Lock files
/// are never unlinked or replaced.
#[derive(Debug)]
pub struct MaintenanceGuard {
    config: ConfigIdentity,
    _launch: Option<File>,
    _lifetime: Option<File>,
}

/// The config directory as it exists: never created, and as private as a core demands.
#[cfg(unix)]
fn existing_config(config: &Path) -> io::Result<PathBuf> {
    let config = fs::canonicalize(config)?;
    let m = fs::metadata(&config)?;
    check_unshared_directory(&config, &m, rustix::process::geteuid().as_raw())?;
    Ok(config)
}

#[cfg(unix)]
fn probe_shared(path: &Path) -> Result<Option<File>, InstanceError> {
    let f = match OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    regular(&f, path)?;
    flock(&f, FlockOperation::NonBlockingLockShared).map_err(|e| {
        if e == rustix::io::Errno::WOULDBLOCK {
            InstanceError::AlreadyRunning
        } else {
            InstanceError::Io(e.into())
        }
    })?;
    Ok(Some(f))
}

impl MaintenanceGuard {
    /// For a preview: creates and changes nothing. Existing lock files are opened
    /// read-only and locked shared without waiting; a missing lock file means no core ever
    /// used the directory, which is not an error here (the database lease still decides).
    ///
    /// # Errors
    /// [`InstanceError::AlreadyRunning`] while a core holds a lock; I/O errors for a
    /// missing or unsafe directory, a symlinked or foreign lock file.
    pub fn inspect(config: &Path) -> Result<Self, InstanceError> {
        let config = ConfigIdentity::existing(config)?;
        let launch = probe_shared(&config.launch_path())?;
        let lifetime = probe_shared(&config.lifetime_path())?;
        Ok(Self {
            config,
            _launch: launch,
            _lifetime: lifetime,
        })
    }

    /// For an apply: both locks exclusively without waiting, creating a lock file that does
    /// not exist yet (owner only). The directory itself must already exist.
    ///
    /// # Errors
    /// As [`Self::inspect`].
    pub fn acquire(config: &Path) -> Result<Self, InstanceError> {
        let config = ConfigIdentity::existing(config)?;
        let launch = lock(&config.launch_path())?;
        let lifetime = lock(&config.lifetime_path())?;
        Ok(Self {
            config,
            _launch: Some(launch),
            _lifetime: Some(lifetime),
        })
    }

    pub fn config_dir(&self) -> &Path {
        self.config.config_dir()
    }
}

#[cfg(test)]
fn run_isolated_test(name: &str, body: impl FnOnce()) {
    const CHILD_TEST: &str = "EVORCH_CORE_INSTANCE_ISOLATED_TEST";
    const COMPLETED: &str = "evorch isolated test body completed";
    if std::env::var(CHILD_TEST).ok().as_deref() == Some(name) {
        body();
        println!("{COMPLETED}");
        return;
    }

    // A sibling's fork inherits even CLOEXEC descriptors until exec and can
    // prolong a dropped lock's OFD. The child also has its own umask.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD_TEST, name)
        .output()
        .unwrap();
    // libtest exits successfully even if an incorrect filter ran no tests.
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains(COMPLETED),
        "{name}: {output:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Under an empty umask a plain bind creates the file 0777; this one must
    /// still create it 0600, with no chmod afterwards to hide a window.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_private_socket_is_created_owner_only_whatever_the_umask() {
        run_isolated_test(
            "tests::a_private_socket_is_created_owner_only_whatever_the_umask",
            check_private_socket_with_empty_umask,
        );
    }

    #[cfg(target_os = "linux")]
    fn check_private_socket_with_empty_umask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let previous = rustix::process::umask(rustix::fs::Mode::empty());
        let bound = bind_owner_only(&path);
        rustix::process::umask(previous);
        let _listener = bound.unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert!(
            bind_private_socket(&path).is_err(),
            "an existing path is never replaced"
        );
    }

    // Given: a runtime directory too deep to hold the socket name, and a short fallback
    // When: the socket is placed
    // Then: it goes below the fallback, and a runtime directory that fits is still used
    #[cfg(unix)]
    #[test]
    fn a_runtime_directory_too_deep_for_a_socket_falls_back() {
        let config = tempfile::tempdir().unwrap();
        fs::set_permissions(config.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let identity = ConfigIdentity::new(config.path()).unwrap();
        let fallback = tempfile::tempdir_in("/tmp").unwrap();
        let fallback = fs::canonicalize(fallback.path()).unwrap();
        let deep = tempfile::tempdir().unwrap();
        let deep = fs::canonicalize(deep.path()).unwrap().join("d".repeat(100));
        fs::DirBuilder::new().mode(0o700).create(&deep).unwrap();

        let socket = identity
            .socket_with_runtime_dir(Some(&deep), &fallback)
            .unwrap();
        assert!(socket.starts_with(&fallback), "{}", socket.display());

        let short = fallback.join("r");
        fs::DirBuilder::new().mode(0o700).create(&short).unwrap();
        let socket = identity
            .socket_with_runtime_dir(Some(&short), &fallback)
            .unwrap();
        assert!(socket.starts_with(&short), "{}", socket.display());
    }

    #[test]
    fn inspect_changes_nothing_and_a_missing_lock_means_no_core() {
        let temp = tempfile::tempdir().unwrap();
        let private = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let dir = private.config_dir();
        let guard = MaintenanceGuard::inspect(dir).unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        drop(guard);
        assert!(MaintenanceGuard::inspect(&dir.join("absent")).is_err());
    }

    #[test]
    fn a_running_or_starting_core_is_refused_by_both_modes_and_blocks_a_new_one() {
        run_isolated_test(
            "tests::a_running_or_starting_core_is_refused_by_both_modes_and_blocks_a_new_one",
            check_maintenance_lock_reacquisition,
        );
    }

    fn check_maintenance_lock_reacquisition() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let config = ConfigIdentity::new(&dir.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        assert!(matches!(
            MaintenanceGuard::inspect(config.config_dir()),
            Err(InstanceError::AlreadyRunning)
        ));
        assert!(matches!(
            MaintenanceGuard::acquire(config.config_dir()),
            Err(InstanceError::AlreadyRunning)
        ));
        drop(launch);
        let held = MaintenanceGuard::acquire(config.config_dir()).unwrap();
        assert!(matches!(
            LaunchGuard::acquire(&config),
            Err(InstanceError::AlreadyRunning)
        ));
        let lifetime_probe = MaintenanceGuard::inspect(config.config_dir());
        assert!(matches!(lifetime_probe, Err(InstanceError::AlreadyRunning)));
        drop(held);
        MaintenanceGuard::inspect(config.config_dir()).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn lifetime_probe_releases_the_lock_while_a_duplicate_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(dir.path()).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        let path = config.lifetime_path();
        let probe = lock(&path).unwrap();
        // Like a child between fork and exec, the duplicate keeps the probe's
        // open file description alive even after the original FD is closed.
        let inherited = probe.try_clone().unwrap();
        assert!(!launch.lifetime_available().unwrap());
        assert!(LaunchGuard::lifetime_available_from_probe(Ok(probe)).unwrap());
        let _owner = lock(&path).expect("the next owner can lock despite the inherited FD");
        drop(inherited);
    }

    /// A canonical 0700 directory to build refused paths in.
    #[cfg(unix)]
    fn private_root() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, root)
    }

    #[cfg(unix)]
    fn make_dir(path: &Path, mode: u32) {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn make_file(path: &Path, mode: u32) {
        fs::write(path, b"").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    #[track_caller]
    fn assert_refused<T, E: std::fmt::Display>(
        result: Result<T, E>,
        check: &str,
        path: &Path,
        observed: &str,
    ) {
        let text = result.err().expect("the path is refused").to_string();
        let head = format!("unsafe core IPC path (check={check} path={path:?}");
        assert!(text.starts_with(&head), "{text}");
        assert!(text.contains(observed), "{observed} is not in: {text}");
    }

    // Given: one object for each way a private path can be wrong
    // When: it is checked
    // Then: the refusal names that check, the path, and the expected and actual values
    #[cfg(unix)]
    #[test]
    fn a_refused_private_path_says_which_check_failed_and_what_it_saw() {
        let (_dir, root) = private_root();
        let uid = rustix::process::geteuid().as_raw();

        let open = root.join("open");
        make_dir(&open, 0o755);
        assert_refused(
            check(&open, true),
            "mode",
            &open,
            "expected_mode=0700 actual_mode=0755",
        );
        let wide = root.join("wide");
        make_file(&wide, 0o644);
        assert_refused(
            check(&wide, false),
            "mode",
            &wide,
            "type=file symlink=false expected_mode=0600 actual_mode=0644",
        );
        let file = root.join("file");
        make_file(&file, 0o700);
        assert_refused(check(&file, true), "not-a-directory", &file, "type=file");
        let link = root.join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        assert_refused(
            check(&link, true),
            "symlink,not-a-directory,mode",
            &link,
            "type=symlink symlink=true",
        );
        let other = uid.wrapping_add(1);
        let metadata = fs::symlink_metadata(&root).unwrap();
        let owners = format!("expected_uid={other} actual_uid={uid}");
        assert_refused(
            check_private(&root, &metadata, true, other),
            "owner",
            &root,
            &owners,
        );
        assert_refused(
            check_unshared_directory(&root, &metadata, other),
            "owner",
            &root,
            &owners,
        );

        let shared = root.join("shared");
        make_dir(&shared, 0o770);
        assert_refused(
            MaintenanceGuard::inspect(&shared),
            "group-or-other-writable",
            &shared,
            "actual_mode=0770",
        );
        assert_refused(
            MaintenanceGuard::inspect(&file),
            "not-a-directory",
            &file,
            "type=file",
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_lock_or_record_file_says_how_it_is_not_the_one_opened() {
        let (_dir, root) = private_root();
        let first = root.join("first");
        make_file(&first, 0o600);
        let second = root.join("second");
        make_file(&second, 0o600);
        let opened = File::open(&first).unwrap();
        assert_refused(
            regular(&opened, &second),
            "replaced",
            &second,
            "path_dev_ino=",
        );

        fs::hard_link(&first, root.join("again")).unwrap();
        assert_refused(
            regular(&opened, &first),
            "link-count",
            &first,
            "expected_links=1 actual_links=2",
        );

        let directory = root.join("directory");
        make_dir(&directory, 0o600);
        assert_refused(
            regular(&File::open(&directory).unwrap(), &directory),
            "not-a-regular-file,link-count",
            &directory,
            "type=directory",
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_endpoint_says_which_part_of_the_path_is_wrong() {
        let (_dir, root) = private_root();
        for (path, check) in [
            ("relative/s", "not-absolute"),
            ("/a/../s", "parent-dir-component"),
            ("/", "no-parent"),
        ] {
            let path = Path::new(path);
            assert_refused(validate_endpoint_path(path), check, path, "");
        }

        let real = root.join("real");
        make_dir(&real, 0o700);
        make_dir(&real.join("sub"), 0o700);
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = link.join("sub/s");
        assert_refused(
            validate_endpoint_path(&path),
            "parent-not-canonical",
            &path,
            &format!(
                "given_parent={:?} canonical_parent={:?}",
                link.join("sub"),
                real.join("sub")
            ),
        );

        let file = real.join("s");
        make_file(&file, 0o600);
        assert_refused(validate_socket(&file), "not-a-socket", &file, "type=file");
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_workspace_or_endpoint_record_says_why() {
        let (_dir, root) = private_root();
        let relative = Path::new("leaf");
        assert_refused(
            prepare_support_workspace(relative),
            "no-grandparent",
            relative,
            "",
        );

        let real = root.join("real");
        make_dir(&real, 0o700);
        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        let through = link.join("real/id/support-workspace");
        assert_refused(
            prepare_support_workspace(&through),
            "not-canonical",
            &link.join("real/id"),
            &format!("canonical={:?}", real.join("id")),
        );
        let used = real.join("id/support-workspace");
        prepare_support_workspace(&used).unwrap();
        make_file(&used.join("left"), 0o600);
        assert_refused(prepare_support_workspace(&used), "not-empty", &used, "");

        let config = ConfigIdentity::new(&root.join("config")).unwrap();
        let socket = root.join("other.sock");
        let record = EndpointRecord {
            identity: config.identity().to_owned(),
            socket: socket.clone(),
            epoch: 1,
        };
        make_file(&config.record_path(), 0o600);
        fs::write(config.record_path(), serde_json::to_vec(&record).unwrap()).unwrap();
        assert_refused(
            config.read_record(),
            "record-socket-name,record-socket-parent-name",
            &socket,
            "expected_name=",
        );
    }

    #[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
    #[test]
    fn a_refused_restart_receipt_says_how_large_it_is() {
        let (_dir, root) = private_root();
        let config = ConfigIdentity::new(&root.join("config")).unwrap();
        make_file(&config.restart_receipt_path(), 0o600);
        let length = handoff::receipt::RECEIPT_LIMIT + 1;
        fs::write(config.restart_receipt_path(), vec![b'x'; length]).unwrap();
        // The reader opens the file through the directory it verified, so only its name is
        // the same on every platform.
        let text = config.read_restart_receipt().unwrap_err().to_string();
        assert!(
            text.starts_with("unsafe core IPC path (check=receipt-too-large path="),
            "{text}"
        );
        assert!(text.contains(&format!("actual={length}")), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_lock_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, b"").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join(".evorch-core.lock")).unwrap();
        assert!(MaintenanceGuard::inspect(dir.path()).is_err());
        assert!(MaintenanceGuard::acquire(dir.path()).is_err());
    }
}

/// Prepare only the config-scoped workspace leaf, never adopt an existing tree.
/// This also recreates a removed leaf without changing its identity.
#[cfg(unix)]
pub fn prepare_support_workspace(path: &Path) -> io::Result<()> {
    let directory = path
        .parent()
        .ok_or_else(|| rejected_path("no-parent", path, ""))?;
    let private = directory
        .parent()
        .ok_or_else(|| rejected_path("no-grandparent", path, ""))?;
    check(private, true)?;
    for root in [directory, path] {
        match fs::DirBuilder::new().mode(0o700).create(root) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        check(root, true)?;
        let canonical = fs::canonicalize(root)?;
        if canonical != root {
            return Err(rejected_path(
                "not-canonical",
                root,
                format_args!(" canonical={canonical:?}"),
            ));
        }
    }
    if fs::read_dir(path)?.next().is_some() {
        return Err(rejected_path("not-empty", path, ""));
    }
    Ok(())
}

#[cfg(unix)]
fn runtime_parent(runtime: Option<&Path>, fallback: &Path) -> io::Result<PathBuf> {
    match runtime {
        Some(path) => {
            if !path.is_absolute() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "XDG_RUNTIME_DIR must be absolute",
                ));
            }
            check(path, true)?;
            fs::canonicalize(path)
        }
        None => Ok(fallback.to_path_buf()),
    }
}

#[cfg(unix)]
fn private_runtime_directory(parent: &Path) -> io::Result<PathBuf> {
    if !parent.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC parent must be absolute",
        ));
    }
    let dir = fs::canonicalize(parent)?.join(format!(
        "evorch-core-{}",
        rustix::process::geteuid().as_raw()
    ));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    check(&dir, true)?;
    Ok(dir)
}

#[cfg(all(test, unix))]
mod support_workspace_tests {
    use super::*;

    #[test]
    fn private_support_leaf_is_reusable_but_ignores_no_content_or_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let identity = ConfigIdentity::new(&dir.path().join("config")).unwrap();
        let private = private_runtime_directory(dir.path()).unwrap();
        let root = private.join(identity.identity()).join("support-workspace");
        prepare_support_workspace(&root).unwrap();
        assert_eq!(root.canonicalize().unwrap(), root);
        assert_eq!(std::fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
        let unexpected = root.join("keep-me");
        fs::write(&unexpected, "contents").unwrap();
        assert!(prepare_support_workspace(&root).is_err());
        assert_eq!(fs::read_to_string(&unexpected).unwrap(), "contents");
        fs::remove_file(&unexpected).unwrap();
        fs::remove_dir(&root).unwrap();
        let unrelated = dir.path().join("unrelated");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&unrelated)
            .unwrap();
        std::os::unix::fs::symlink(&unrelated, &root).unwrap();
        assert!(prepare_support_workspace(&root).is_err());
        fs::remove_file(&root).unwrap();
        prepare_support_workspace(&root).unwrap();
        assert!(root.read_dir().unwrap().next().is_none());
    }
}
