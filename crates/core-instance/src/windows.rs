//! Windows primitives for the same launch election, lifetime and discovery as Unix.
//! A zero-share CreateFile handle holds an exclusive lock through its last duplicate.
//! The pipe namespace has no stale filesystem node to remove.
pub(super) mod image;
use super::{ConfigIdentity, Instance, InstanceError, LaunchGuard, unsafe_path};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_security::{
    create_file, ensure_private, open_private, validate_private_file, verify_owner,
    with_private_security,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_INVALID_PARAMETER, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED,
        ERROR_SHARING_VIOLATION, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, STILL_ACTIVE,
        SetHandleInformation,
    },
    Storage::FileSystem::{
        CREATE_NEW, FILE_APPEND_DATA, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_ALWAYS, SECURITY_IDENTIFICATION,
    },
    System::{
        Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
        Pipes::GetNamedPipeServerProcessId,
        Threading::{
            CREATE_NO_WINDOW, GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

pub(super) fn create_config(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    ensure_private(path)
}

pub(super) fn existing_config(config: &Path) -> io::Result<(PathBuf, File, String)> {
    let directory = open_private(config)?;
    let canonical = config.canonicalize()?;
    let pinned = windows_security::identity(&directory)?;
    if pinned != windows_security::identity(&open_private(&canonical)?)? {
        return Err(unsafe_path());
    }
    // Keep the canonical digest used by existing launchers, lock records and
    // recovery. SQLite's Win32 VFS treats every leading double backslash as
    // UNC, even a local verbatim drive path. Its shared UNC lock handle can
    // leave FULL checkpoints busy after concurrent readers finish. Use a
    // conventional drive name only if it round-trips to the same private dir.
    let identity = identity(&canonical);
    let path = dunce::simplified(&canonical);
    if path != canonical
        && (windows_security::identity(&open_private(path)?)? != pinned
            || path.canonicalize()? != canonical)
    {
        return Err(unsafe_path());
    }
    Ok((path.to_owned(), directory, identity))
}

fn identity(config: &Path) -> String {
    let bytes: Vec<_> = config
        .as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect();
    format!("{:x}", Sha256::digest(bytes))
}

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub(super) fn temporary_record(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().make_in(dir, |path| {
        create_file(
            path,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            SHARE_ALL,
            CREATE_NEW,
        )
    })
}

pub(super) fn open_log(path: &Path) -> io::Result<File> {
    create_file(
        path,
        FILE_GENERIC_READ | FILE_APPEND_DATA,
        SHARE_ALL,
        OPEN_ALWAYS,
    )
}

fn read_file(path: &Path, sharing: u32) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    validate_private_file(&file)?;
    Ok(file)
}

pub(super) fn read_record_file(path: &Path) -> io::Result<File> {
    read_file(path, SHARE_ALL)
}

fn lock_error(error: io::Error) -> InstanceError {
    if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
        InstanceError::AlreadyRunning
    } else {
        error.into()
    }
}

pub(super) fn lock(path: &Path) -> Result<File, InstanceError> {
    create_file(path, FILE_GENERIC_READ | FILE_GENERIC_WRITE, 0, OPEN_ALWAYS).map_err(lock_error)
}

pub(super) fn probe_shared(path: &Path) -> Result<Option<File>, InstanceError> {
    match read_file(path, FILE_SHARE_READ) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(lock_error(error)),
    }
}

/// A share violation on its own is insufficient. An attributes-only
/// handle could name a file locked by a different owner. The transferred
/// handle must itself have read/write data rights. Access would otherwise
/// be impossible alongside a zero-share owner. Probe with all sharing
/// enabled so the probe itself cannot cause the conflict.
pub(super) fn validate_lock(file: &File, path: &Path) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_READ_DATA, FILE_WRITE_DATA};
    validate_private_file(file)?;
    let rights = windows_security::startup::granted_access(file)?;
    let data = FILE_READ_DATA | FILE_WRITE_DATA;
    let named = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if rights & data != data
        || windows_security::identity(file)? != windows_security::identity(&named)?
    {
        return Err(unsafe_path());
    }
    for access in [FILE_READ_DATA, FILE_WRITE_DATA, DELETE] {
        let probe = OpenOptions::new()
            .access_mode(access)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path);
        if !matches!(probe, Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32)) {
            return Err(unsafe_path());
        }
    }
    Ok(())
}

/// A shell may have passed inheritable pipe handles to this client. Even when
/// Command supplies NUL for the child's standard streams, CreateProcess can
/// inherit the original handles as well. That keeps a capturing shell waiting
/// for EOF until Core exits. Rust duplicates explicitly forwarded stdio itself.
fn protect_client_pipes() -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType};
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: GetStdHandle borrows the process standard handle. Only its
        // inheritance bit changes. It remains open and usable by the client.
        unsafe {
            let handle = GetStdHandle(stream);
            if !handle.is_null()
                && handle != INVALID_HANDLE_VALUE
                && GetFileType(handle) == FILE_TYPE_PIPE
                && SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

impl LaunchGuard {
    /// Core is a resident service with otherwise unused stdin. Pass the lock as one
    /// of the child's standard handles, keeping the original non-inheritable.
    pub fn spawn(&self, mut command: Command) -> io::Result<Child> {
        protect_client_pipes()?;
        command
            .creation_flags(CREATE_NO_WINDOW)
            .arg("--launch-fd")
            .arg("0");
        command.stdin(Stdio::from(self.file.try_clone()?)).spawn()
    }

    /// # Safety
    /// Call only at process entry, with exclusive ownership of inherited stdin.
    /// No other code may retain that handle or have started using stdin.
    pub unsafe fn adopt(config: &ConfigIdentity, fd: i32) -> io::Result<Self> {
        if fd != 0 {
            return Err(unsafe_path());
        }
        // SAFETY: the entry point transferred exclusive ownership of stdin.
        let file = unsafe { windows_security::startup::take_stdin()? };
        Self::adopt_file(config, file)
    }

    fn adopt_file(config: &ConfigIdentity, file: File) -> io::Result<Self> {
        validate_lock(&file, &config.launch_path())?;
        Ok(Self {
            config: config.clone(),
            file,
        })
    }
}

const PREFIX: &str = r"\\.\pipe\evorch-core-";

impl ConfigIdentity {
    pub fn default_socket(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(format!("{PREFIX}{}", self.identity)))
    }

    pub fn socket(&self, _parent: &Path) -> io::Result<PathBuf> {
        self.default_socket()
    }

    pub fn socket_with_runtime_dir(
        &self,
        _runtime: Option<&Path>,
        _fallback: &Path,
    ) -> io::Result<PathBuf> {
        self.default_socket()
    }

    pub fn support_workspace_path(&self) -> io::Result<PathBuf> {
        Ok(self
            .config
            .join(".evorch-core-support")
            .join("support-workspace"))
    }
}

pub fn prepare_support_workspace(path: &Path) -> io::Result<()> {
    let directory = path.parent().ok_or_else(unsafe_path)?;
    let _config = open_private(directory.parent().ok_or_else(unsafe_path)?)?;
    ensure_private(directory)?;
    let _directory = open_private(directory)?;
    ensure_private(path)?;
    if path.read_dir()?.next().is_some() {
        return Err(unsafe_path());
    }
    Ok(())
}

impl Instance {
    pub fn acquire_default(launch: &LaunchGuard) -> Result<Self, InstanceError> {
        Self::acquire(launch, launch.config.config_dir())
    }

    pub fn acquire_with_runtime_dir(
        launch: &LaunchGuard,
        _runtime: Option<&Path>,
        _fallback: &Path,
    ) -> Result<Self, InstanceError> {
        Self::acquire_default(launch)
    }

    pub fn bind(&self) -> io::Result<PipeListener> {
        bind_private_socket(&self.socket)
    }
}

/// Accept only local pipe names generated by ConfigIdentity. Connecting to a UNC
/// path here would present the client's network credentials to a remote machine.
pub fn validate_endpoint_path(path: &Path) -> io::Result<()> {
    let name = path
        .to_str()
        .and_then(|s| s.strip_prefix(PREFIX))
        .ok_or_else(unsafe_path)?;
    if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(unsafe_path());
    }
    Ok(())
}

/// Only validates the name. The kernel object's owner is checked on the actual connection.
pub fn validate_socket(path: &Path) -> io::Result<()> {
    validate_endpoint_path(path)
}

pub struct PipeListener {
    path: PathBuf,
    server: NamedPipeServer,
}

fn create_pipe(path: &Path, first: bool) -> io::Result<NamedPipeServer> {
    with_private_security(|security| {
        // SAFETY: the security descriptor is valid throughout the synchronous creation.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(path, security.cast())
        }
    })
}

pub fn bind_private_socket(path: &Path) -> io::Result<PipeListener> {
    validate_endpoint_path(path)?;
    Ok(PipeListener {
        path: path.to_owned(),
        server: create_pipe(path, true)?,
    })
}

impl PipeListener {
    /// The private name originally bound with first_pipe_instance.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        loop {
            let connection = self.server.connect().await;
            // Keep a live instance under the protected DACL during every handoff,
            // even when the peer disconnected before we could accept it.
            let next = create_pipe(&self.path, false)?;
            let server = std::mem::replace(&mut self.server, next);
            match connection {
                Ok(()) => return Ok(server),
                Err(e)
                    if matches!(
                        e.raw_os_error().map(|code| code as u32),
                        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
                    ) =>
                {
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Open before sending any handshake bytes. Never grant the server impersonation rights.
pub fn connect_pipe(path: &Path) -> io::Result<(NamedPipeClient, u32)> {
    validate_endpoint_path(path)?;
    let client = ClientOptions::new()
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)?;
    verify_owner(&client)?;
    let mut pid = 0;
    // SAFETY: the client owns the live pipe and pid is writable.
    if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((client, pid))
}

pub fn process_exists(pid: u32) -> bool {
    // SAFETY: on success OpenProcess transfers a live handle, closed by OwnedHandle.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return io::Error::last_os_error().raw_os_error() != Some(ERROR_INVALID_PARAMETER as i32);
    }
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut status = 0;
    // SAFETY: process remains open and status is writable. Preserve logs on query failure.
    unsafe {
        GetExitCodeProcess(process.as_raw_handle(), &mut status) == 0
            || status == STILL_ACTIVE as u32
    }
}

#[cfg(test)]
mod wal;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MaintenanceGuard;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn live_start_tracks_a_process_through_exit_without_waiting_for_pid_reuse() {
        use crate::handoff::receipt::ProcessStart;
        const CHILD: &str = "EVORCH_TEST_PROCESS_START_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let mut message = String::new();
            io::stdin().read_line(&mut message).unwrap();
            return;
        }
        assert_eq!(
            ProcessStart::live_start_ticks(std::process::id()).unwrap(),
            Some(ProcessStart::current().unwrap().start_ticks)
        );
        assert!(ProcessStart::live_start_ticks(0).is_err());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .arg("live_start_tracks_a_process_through_exit_without_waiting_for_pid_reuse")
            .env(CHILD, "1")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let observed = ProcessStart::live_start_ticks(pid);
        drop(child.stdin.take());
        let status = child.wait().unwrap();
        assert!(status.success());
        // The child handle is deliberately still open, so there is a
        // signaled process object even if its exit code could mean active.
        let opened = observed.unwrap().unwrap();
        assert!(opened > 0);
        assert_eq!(ProcessStart::live_start_ticks(pid).unwrap(), None);
    }

    #[test]
    fn only_config_scoped_local_names_are_accepted() {
        let id = "a".repeat(64);
        validate_endpoint_path(Path::new(&format!("{PREFIX}{id}"))).unwrap();
        for bad in [
            format!(r"\\remote\pipe\evorch-core-{id}"),
            format!(r"{PREFIX}{id}\subpipe"),
            format!("{PREFIX}{}", "g".repeat(64)),
            format!("{PREFIX}{id}\0"),
        ] {
            assert!(validate_endpoint_path(Path::new(&bad)).is_err());
        }
    }

    #[test]
    fn a_live_listener_owns_its_name_and_accepts_successive_clients() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    let temp = tempfile::tempdir().unwrap();
                    let config = ConfigIdentity::new(&temp.path().join("設定")).unwrap();
                    let launch = LaunchGuard::acquire(&config).unwrap();
                    let instance = Instance::acquire_default(&launch).unwrap();
                    let mut listener = instance.bind().unwrap();
                    assert!(instance.bind().is_err());
                    assert!(instance.publish(0).is_err());
                    instance.publish(17).unwrap();
                    drop(launch);
                    let record = config.read_record().unwrap().unwrap();
                    assert_eq!(record.epoch, 17);
                    assert_eq!(record.socket, config.default_socket().unwrap());
                    let probe = LaunchGuard::acquire(&config).unwrap();
                    assert!(!probe.lifetime_available().unwrap());
                    drop(probe);
                    assert!(matches!(
                        MaintenanceGuard::acquire(config.config_dir()),
                        Err(InstanceError::AlreadyRunning)
                    ));
                    for byte in [7, 8] {
                        let (mut client, pid) = connect_pipe(&record.socket).unwrap();
                        assert_eq!(pid, std::process::id());
                        let mut server = listener.accept().await.unwrap();
                        client.write_u8(byte).await.unwrap();
                        assert_eq!(server.read_u8().await.unwrap(), byte);
                        server.write_u8(byte).await.unwrap();
                        assert_eq!(client.read_u8().await.unwrap(), byte);
                    }
                    drop(listener);
                    drop(instance);
                    assert!(config.read_record().unwrap().is_none());
                    MaintenanceGuard::acquire(config.config_dir()).unwrap();
                })
                .await
                .unwrap();
            });
    }

    #[test]
    fn lock_identity_and_maintenance_exclusion_follow_the_duplicated_handle() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        let other = ConfigIdentity::new(&temp.path().join("another")).unwrap();
        assert!(LaunchGuard::adopt_file(&other, launch.file.try_clone().unwrap()).is_err());
        let inherited = LaunchGuard::adopt_file(&config, launch.file.try_clone().unwrap()).unwrap();
        drop(launch);
        assert!(matches!(
            MaintenanceGuard::inspect(config.config_dir()),
            Err(InstanceError::AlreadyRunning)
        ));
        assert!(matches!(
            LaunchGuard::acquire(&config),
            Err(InstanceError::AlreadyRunning)
        ));
        drop(inherited);
        let held = MaintenanceGuard::inspect(config.config_dir()).unwrap();
        assert!(matches!(
            LaunchGuard::acquire(&config),
            Err(InstanceError::AlreadyRunning)
        ));
        drop(held);
        LaunchGuard::acquire(&config).unwrap();
    }

    #[test]
    fn an_attributes_handle_cannot_claim_another_owners_exclusion() {
        let dir = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&dir.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        let instance = Instance::acquire_default(&launch).unwrap();
        let path = config.lifetime_path();
        let attributes = OpenOptions::new()
            .access_mode(
                FILE_READ_ATTRIBUTES | windows_sys::Win32::Storage::FileSystem::READ_CONTROL,
            )
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&path)
            .unwrap();
        validate_private_file(&attributes).unwrap();
        assert!(validate_lock(&attributes, &path).is_err());
        validate_lock(&instance._lifetime.try_clone().unwrap(), &path).unwrap();
        drop(instance);
        let shared = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(SHARE_ALL)
            .open(&path)
            .unwrap();
        assert!(validate_lock(&shared, &path).is_err());
    }

    #[test]
    fn launch_lock_survives_launcher_close_and_is_released_on_child_exit() {
        const CONFIG: &str = "EVORCH_TEST_INHERITED_CONFIG";
        const ACK: &str = "inherited launch handle accepted";
        if let Some(directory) = std::env::var_os(CONFIG) {
            let config = ConfigIdentity::new(Path::new(&directory)).unwrap();
            assert_eq!(std::env::args().next_back().as_deref(), Some("0"));
            // SAFETY: isolated child test with exclusive use of redirected stdin.
            let launch = unsafe { LaunchGuard::adopt(&config, 0) }.unwrap();
            assert!(matches!(
                LaunchGuard::acquire(&config),
                Err(InstanceError::AlreadyRunning)
            ));
            let _instance = Instance::acquire_default(&launch).unwrap();
            drop(launch);
            assert_eq!(
                unsafe {
                    windows_sys::Win32::Storage::FileSystem::GetFileType(
                        io::stdin().as_raw_handle(),
                    )
                },
                windows_sys::Win32::Storage::FileSystem::FILE_TYPE_CHAR
            );
            println!("{ACK}");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let launch = LaunchGuard::acquire(&config).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env(CONFIG, config.config_dir())
            .args([
                "--exact",
                "--nocapture",
                "--",
                "windows::tests::launch_lock_survives_launcher_close_and_is_released_on_child_exit",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = launch.spawn(command).unwrap();
        drop(launch);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains(ACK),
            "{output:?}"
        );
        MaintenanceGuard::acquire(config.config_dir()).unwrap();
    }

    #[test]
    fn lock_files_with_another_name_are_refused() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        drop(LaunchGuard::acquire(&config).unwrap());
        fs::hard_link(config.launch_path(), config.config_dir().join("alias")).unwrap();
        assert!(LaunchGuard::acquire(&config).is_err());
        assert!(MaintenanceGuard::inspect(config.config_dir()).is_err());
    }
}
