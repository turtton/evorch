//! Windows primitives for the same launch election, lifetime and discovery as Unix.
//! A zero-share CreateFile handle holds an exclusive lock through its last duplicate.
//! The pipe namespace has no stale filesystem node to remove. The one process this crate
//! starts is the core ([`LaunchGuard::spawn_core`]).
use super::{ConfigIdentity, Instance, InstanceError, LaunchGuard, rejected_path, unsafe_path};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io,
    marker::PhantomData,
    os::windows::{
        ffi::OsStrExt,
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
        process::ExitStatusExt,
    },
    path::{Path, PathBuf},
    process::ExitStatus,
    ptr::{null, null_mut},
};
use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};
use windows_security::{
    TrustedExecutable, create_file, ensure_private, open_private, validate_private_file,
    verify_owner, with_private_security,
};
use windows_sys::{
    Wdk::Foundation::{NtQueryObject, ObjectBasicInformation},
    Win32::{
        Foundation::{
            DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_BROKEN_PIPE, ERROR_NO_DATA,
            ERROR_PIPE_NOT_CONNECTED, ERROR_SHARING_VIOLATION, GetHandleInformation, HANDLE,
            HANDLE_FLAG_INHERIT, HANDLE_FLAG_PROTECT_FROM_CLOSE, INVALID_HANDLE_VALUE,
            SetHandleInformation, TRUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CREATE_NEW, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
            FILE_NAME_OPENED, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FILE_TYPE_PIPE, FILE_WRITE_DATA,
            GetFileType, GetFinalPathNameByHandleW, OPEN_ALWAYS, SECURITY_IDENTIFICATION,
            VOLUME_NAME_NONE,
        },
        System::{
            Console::{GetStdHandle, STD_ERROR_HANDLE},
            Pipes::GetNamedPipeServerProcessId,
            Threading::{
                CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList,
                EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, GetExitCodeProcess,
                InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
                UpdateProcThreadAttribute, WaitForSingleObject,
            },
            WindowsProgramming::PUBLIC_OBJECT_BASIC_INFORMATION,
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
        return Err(rejected_path(
            "canonical-is-another-directory",
            config,
            format_args!(" canonical={canonical:?}"),
        ));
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
        return Err(rejected_path(
            "simplified-is-another-directory",
            path,
            format_args!(" canonical={canonical:?}"),
        ));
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

/// Open only: the caller checks the file it got before using it.
fn open_existing(path: &Path, sharing: u32) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .share_mode(sharing)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn open_record(path: &Path) -> io::Result<File> {
    open_existing(path, SHARE_ALL)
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
    let file = match open_existing(path, FILE_SHARE_READ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(lock_error(error)),
    };
    validate_private_file(&file)?;
    Ok(Some(file))
}

/// Open a private file (the launcher's crash ledger); `None` when there is none.
pub fn open_private_file(path: &Path) -> io::Result<Option<File>> {
    let file = match open_existing(path, SHARE_ALL) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    validate_private_file(&file)?;
    Ok(Some(file))
}

/// Create a new private file; an existing one is an error.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    create_file(
        path,
        FILE_GENERIC_READ | FILE_GENERIC_WRITE,
        SHARE_ALL,
        CREATE_NEW,
    )
}

/// An `evorch-core` executable that only trusted principals can change, pinned until
/// dropped.
pub struct CoreExecutable(TrustedExecutable);
impl CoreExecutable {
    pub fn open(path: &Path) -> io::Result<Self> {
        TrustedExecutable::open(path).map(Self)
    }
    /// The checked path: the one that is started.
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

/// A core started by [`LaunchGuard::spawn_core`]. Dropping it does not end the process.
pub struct CoreChild {
    process: OwnedHandle,
    pid: u32,
}
impl CoreChild {
    pub fn id(&self) -> u32 {
        self.pid
    }
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let process = self.process.as_raw_handle();
        // SAFETY: a live process handle; a zero timeout only queries.
        match unsafe { WaitForSingleObject(process, 0) } {
            WAIT_TIMEOUT => Ok(None),
            WAIT_OBJECT_0 => {
                let mut code = 0;
                // SAFETY: a live process handle and a writable output.
                if unsafe { GetExitCodeProcess(process, &mut code) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(Some(ExitStatus::from_raw(code)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}

fn duplicate(handle: HANDLE, inherit: bool) -> io::Result<OwnedHandle> {
    let mut duplicate = null_mut();
    // SAFETY: the pseudo handle names this process and the output is writable.
    if unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            handle,
            GetCurrentProcess(),
            &mut duplicate,
            0,
            inherit.into(),
            DUPLICATE_SAME_ACCESS,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful duplication transfers the new handle to us.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate) })
}

fn null_device() -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open("NUL")
}

/// This process's standard error if it is a file or a pipe, so the core's diagnostics
/// follow it; a console or nothing becomes the null device (the core gets no console).
fn child_stderr() -> io::Result<OwnedHandle> {
    // SAFETY: querying a standard handle.
    let parent = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    // SAFETY: only queried; a null or invalid handle is of unknown type.
    if matches!(
        unsafe { GetFileType(parent) },
        FILE_TYPE_DISK | FILE_TYPE_PIPE
    ) {
        duplicate(parent, true)
    } else {
        duplicate(null_device()?.as_raw_handle(), true)
    }
}

/// A process attribute list that limits inheritance to the handles it borrows.
struct InheritOnly<'a> {
    buffer: Vec<usize>,
    _handles: PhantomData<&'a [HANDLE]>,
}
impl<'a> InheritOnly<'a> {
    fn new(handles: &'a [HANDLE]) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: the first call only reports the size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
        let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: an aligned buffer of the reported size.
        if unsafe { InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 1, 0, &mut size) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        // From here on, drop deletes the initialised list.
        let mut list = Self {
            buffer,
            _handles: PhantomData,
        };
        // SAFETY: the list is initialised, and the handles outlive it.
        if unsafe {
            UpdateProcThreadAttribute(
                list.buffer.as_mut_ptr().cast(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(handles),
                null_mut(),
                null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(list)
    }
}
impl Drop for InheritOnly<'_> {
    fn drop(&mut self) {
        // SAFETY: initialised by `new` and deleted once.
        unsafe { DeleteProcThreadAttributeList(self.buffer.as_mut_ptr().cast()) };
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

/// `arg` quoted for the MSVC runtime's parsing of a command line into `argv`.
fn quote_arg(arg: &OsStr) -> Vec<u16> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    let mut quoted = vec![QUOTE];
    // Backslashes are literal except before a quote, where each must be doubled.
    let mut backslashes = 0;
    for unit in arg.encode_wide() {
        match unit {
            BACKSLASH => backslashes += 1,
            QUOTE => {
                quoted.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
                quoted.push(QUOTE);
                backslashes = 0;
            }
            _ => {
                quoted.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                quoted.push(unit);
                backslashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    quoted.push(QUOTE);
    quoted
}

/// The access the handle was opened with.
fn granted_access(handle: HANDLE) -> io::Result<u32> {
    let mut info = PUBLIC_OBJECT_BASIC_INFORMATION::default();
    // SAFETY: a writable structure of the requested class and size.
    let status = unsafe {
        NtQueryObject(
            handle,
            ObjectBasicInformation,
            (&raw mut info).cast(),
            size_of::<PUBLIC_OBJECT_BASIC_INFORMATION>() as u32,
            null_mut(),
        )
    };
    if status < 0 {
        return Err(unsafe_path());
    }
    Ok(info.GrantedAccess)
}

/// The name the file object was opened by, without its volume. A named stream of a file
/// is spelled with a `:`, the default data stream is not.
fn opened_name(file: &File) -> io::Result<Vec<u16>> {
    let mut name = vec![0u16; 32768];
    // SAFETY: live handle and a writable buffer of the given length.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            name.as_mut_ptr(),
            name.len() as u32,
            FILE_NAME_OPENED | VOLUME_NAME_NONE,
        )
    } as usize;
    if len == 0 || len >= name.len() {
        return Err(unsafe_path());
    }
    name.truncate(len);
    Ok(name)
}

/// Whether the file object behind `handle` is this configuration's launch lock, held
/// exclusively. Checked through a duplicate, so the caller's handle is only read.
fn prove_launch_lock(config: &ConfigIdentity, handle: HANDLE) -> io::Result<()> {
    let probe = File::from(duplicate(handle, false)?);
    // Sharing is per stream: the proof below needs the handle to be on the stream it opens.
    if opened_name(&probe)?.contains(&u16::from(b':')) {
        return Err(unsafe_path());
    }
    validate_private_file(&probe)?;
    let launch = config.launch_path();
    let open = |access: u32| {
        OpenOptions::new()
            .access_mode(access)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&launch)
    };
    // An open for attributes only takes no part in sharing checks.
    if windows_security::identity(&open(FILE_READ_ATTRIBUTES)?)?
        != windows_security::identity(&probe)?
    {
        return Err(unsafe_path());
    }
    // These opens share every access, so they fail only if some open of the stream does
    // not share reading (or writing). The handle holds data access; an exclusive open
    // other than itself could therefore not coexist with it.
    for access in [FILE_READ_DATA, FILE_WRITE_DATA] {
        match open(access) {
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => (),
            _ => return Err(unsafe_path()),
        }
    }
    Ok(())
}

impl LaunchGuard {
    /// Start `core` as the core of this guard's configuration, handing it this election:
    /// `<core> --config-dir <dir> --launch-handle <n>`. The child inherits a duplicate of
    /// the launch handle and its three standard handles, nothing else, and takes the
    /// election over with [`Self::adopt`].
    pub fn spawn_core(&self, core: &CoreExecutable) -> io::Result<CoreChild> {
        let launch = duplicate(self.file.as_raw_handle(), true)?;
        let stdin = duplicate(null_device()?.as_raw_handle(), true)?;
        let stdout = duplicate(null_device()?.as_raw_handle(), true)?;
        let stderr = child_stderr()?;
        let inherited = [&launch, &stdin, &stdout, &stderr].map(AsRawHandle::as_raw_handle);
        let mut attributes = InheritOnly::new(&inherited)?;

        let application = wide(core.path().as_os_str());
        let mut command = quote_arg(core.path().as_os_str());
        command.extend(" --config-dir ".encode_utf16());
        command.extend(quote_arg(self.config.config_dir().as_os_str()));
        let handle = launch.as_raw_handle() as usize;
        command.extend(format!(" --launch-handle {handle}").encode_utf16());
        command.push(0);
        let directory = wide(self.config.config_dir().as_os_str());

        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        [
            _,
            startup.StartupInfo.hStdInput,
            startup.StartupInfo.hStdOutput,
            startup.StartupInfo.hStdError,
        ] = inherited;
        startup.lpAttributeList = attributes.buffer.as_mut_ptr().cast();
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: the strings are terminated and, with the attribute list and the inherited
        // handles, live across the call. EXTENDED_STARTUPINFO_PRESENT matches the structure
        // behind the pointer.
        #[cfg_attr(
            evorch_noproc,
            expect(
                clippy::disallowed_methods,
                reason = "D-NOPROC exception (#1954 W8): the evorch-core launch"
            )
        )]
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                TRUE,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                null(),
                directory.as_ptr(),
                (&raw const startup).cast::<STARTUPINFOW>(),
                &mut info,
            )
        };
        if created == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful creation transfers both handles to us.
        let (process, _thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(info.hProcess),
                OwnedHandle::from_raw_handle(info.hThread),
            )
        };
        Ok(CoreChild {
            process,
            pid: info.dwProcessId,
        })
    }

    /// Adopt the launch election handed over by [`Self::spawn_core`], without reopening
    /// or relocking. The handle stops being inheritable.
    ///
    /// # Safety
    /// `handle` comes from the command line, is owned by no Rust object and is not closed
    /// concurrently; call at process entry. Ownership passes to the guard only on `Ok`.
    /// On `Err` the handle is neither owned, closed nor modified (inherit flag included).
    pub unsafe fn adopt(config: &ConfigIdentity, handle: RawHandle) -> io::Result<Self> {
        // INVALID_HANDLE_VALUE is also the pseudo handle of this process.
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(unsafe_path());
        }
        let mut flags = 0;
        // SAFETY: only queried; an invalid value is an error.
        if unsafe { GetHandleInformation(handle, &mut flags) } == 0
            || flags & HANDLE_FLAG_INHERIT == 0
            // The guard releases the election by closing the handle.
            || flags & HANDLE_FLAG_PROTECT_FROM_CLOSE != 0
            // SAFETY: only queried.
            || unsafe { GetFileType(handle) } != FILE_TYPE_DISK
            || granted_access(handle)? & (FILE_READ_DATA | FILE_WRITE_DATA)
                != FILE_READ_DATA | FILE_WRITE_DATA
        {
            return Err(unsafe_path());
        }
        prove_launch_lock(config, handle)?;
        // The last step that can fail: until here nothing about the handle changed.
        // SAFETY: the caller keeps the handle open; this clears one flag.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            config: config.clone(),
            // SAFETY: the caller transfers ownership on success.
            file: unsafe { File::from_raw_handle(handle) },
        })
    }
}

const PREFIX: &str = r"\\.\pipe\evorch-core-";

/// The pipe of one core generation. A name of its own means that a pipe which the clients
/// of a dead core still hold open never stands in its successor's way.
pub(super) fn generation_socket(identity: &str) -> PathBuf {
    let generation = uuid::Uuid::new_v4().simple();
    PathBuf::from(format!("{PREFIX}{identity}-{generation}"))
}

/// The config identity in a local pipe name this crate generates:
/// `<identity>` or `<identity>-<generation>`, both hex.
pub(super) fn pipe_identity(path: &Path) -> Option<&str> {
    let name = path.to_str()?.strip_prefix(PREFIX)?;
    let (identity, generation) = match name.split_once('-') {
        Some((identity, generation)) => (identity, Some(generation)),
        None => (name, None),
    };
    let hex = |text: &str, len| text.len() == len && text.bytes().all(|b| b.is_ascii_hexdigit());
    (hex(identity, 64) && generation.is_none_or(|generation| hex(generation, 32)))
        .then_some(identity)
}

impl ConfigIdentity {
    pub fn default_socket(&self) -> io::Result<PathBuf> {
        Ok(PathBuf::from(format!("{PREFIX}{}", self.identity)))
    }

    pub fn socket(&self, _parent: &Path) -> io::Result<PathBuf> {
        self.default_socket()
    }
}

impl Instance {
    pub fn acquire_default(launch: &super::LaunchGuard) -> Result<Self, InstanceError> {
        Self::acquire(launch, launch.config.config_dir())
    }

    pub fn bind(&self) -> io::Result<PipeListener> {
        bind_private_socket(&self.socket)
    }
}

/// Accept only local pipe names generated by ConfigIdentity. Connecting to a UNC
/// path here would present the client's network credentials to a remote machine.
pub fn validate_endpoint_path(path: &Path) -> io::Result<()> {
    pipe_identity(path)
        .map(drop)
        .ok_or_else(|| rejected_path("not-a-local-core-pipe", path, ""))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EndpointRecord, LaunchGuard, MaintenanceGuard};
    use std::os::windows::io::IntoRawHandle;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use windows_sys::Win32::{
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
        System::Threading::{CreateEventW, SetEvent},
    };

    #[test]
    fn only_config_scoped_local_names_are_accepted() {
        let id = "a".repeat(64);
        validate_endpoint_path(Path::new(&format!("{PREFIX}{id}"))).unwrap();
        let generation = "b".repeat(32);
        validate_endpoint_path(Path::new(&format!("{PREFIX}{id}-{generation}"))).unwrap();
        validate_endpoint_path(&generation_socket(&id)).unwrap();
        for bad in [
            format!(r"\\remote\pipe\evorch-core-{id}"),
            format!(r"{PREFIX}{id}\subpipe"),
            format!("{PREFIX}{}", "g".repeat(64)),
            format!("{PREFIX}{id}\0"),
            format!("{PREFIX}{id}-{}", "b".repeat(31)),
            format!("{PREFIX}{id}-{}", "g".repeat(32)),
            format!("{PREFIX}{id}-{generation}-{generation}"),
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
                assert_eq!(record.socket, instance.socket);
                assert_ne!(record.socket, config.default_socket().unwrap());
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
            });
    }

    #[test]
    fn records_name_a_pipe_of_this_configuration_in_either_form() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let read = |socket: PathBuf| {
            let _ = fs::remove_file(config.record_path());
            let file = create_private_file(&config.record_path()).unwrap();
            let record = EndpointRecord {
                identity: config.identity().to_owned(),
                socket,
                epoch: 5,
            };
            serde_json::to_writer(file, &record).unwrap();
            config.read_record()
        };
        for socket in [
            config.default_socket().unwrap(),
            generation_socket(config.identity()),
        ] {
            assert_eq!(read(socket.clone()).unwrap().unwrap().socket, socket);
        }
        let other = generation_socket(&"a".repeat(64));
        assert_eq!(
            read(other).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    #[test]
    fn arguments_are_quoted_for_the_runtime_that_parses_them() {
        for (argument, quoted) in [
            ("", r#""""#),
            ("a b", r#""a b""#),
            (r#"a"b"#, r#""a\"b""#),
            (r"a\b", r#""a\b""#),
            (r"C:\dir with space\", r#""C:\dir with space\\""#),
            (r#"a\\"b"#, r#""a\\\\\"b""#),
            ("設定 dir", r#""設定 dir""#),
        ] {
            assert_eq!(
                String::from_utf16(&quote_arg(OsStr::new(argument))).unwrap(),
                quoted,
                "{argument}"
            );
        }
    }

    fn flags(handle: HANDLE) -> u32 {
        let mut flags = 0;
        // SAFETY: only queried.
        assert_ne!(unsafe { GetHandleInformation(handle, &mut flags) }, 0);
        flags
    }

    fn file_id(handle: HANDLE) -> (u32, u32, u32) {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: only queried; a writable output.
        assert_ne!(unsafe { GetFileInformationByHandle(handle, &mut info) }, 0);
        (
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        )
    }

    fn inheritable(file: &File) -> OwnedHandle {
        duplicate(file.as_raw_handle(), true).unwrap()
    }

    fn open_shared(path: &Path, access: u32, sharing: u32) -> File {
        OpenOptions::new()
            .access_mode(access)
            .share_mode(sharing)
            .open(path)
            .unwrap()
    }

    const READ_WRITE: u32 = FILE_GENERIC_READ | FILE_GENERIC_WRITE;

    /// `adopt` refuses `handle` and leaves it as it was; a `file` is still the same file.
    fn refused(config: &ConfigIdentity, handle: HANDLE, file: bool) {
        let before = (flags(handle), file.then(|| file_id(handle)));
        // SAFETY: the test owns the handle, and nothing else closes it.
        match unsafe { LaunchGuard::adopt(config, handle) } {
            Ok(_) => panic!("adopted"),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}"),
        }
        assert_eq!((flags(handle), file.then(|| file_id(handle))), before);
    }

    #[test]
    fn a_handed_over_election_is_held_by_the_adopter() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        let guard = LaunchGuard::acquire(&config).unwrap();
        let handle = inheritable(&guard.file).into_raw_handle();
        // SAFETY: the duplicate is owned by nothing else.
        let adopted = unsafe { LaunchGuard::adopt(&config, handle) }.unwrap();
        assert_eq!(flags(handle) & HANDLE_FLAG_INHERIT, 0);
        drop(guard);
        assert!(matches!(
            LaunchGuard::acquire(&config),
            Err(InstanceError::AlreadyRunning)
        ));
        drop(adopted);
        LaunchGuard::acquire(&config).unwrap();
    }

    #[test]
    fn anything_but_the_held_election_is_refused_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let config = ConfigIdentity::new(&temp.path().join("config")).unwrap();
        drop(lock(&config.lifetime_path()).unwrap());
        let guard = LaunchGuard::acquire(&config).unwrap();

        let plain = guard.file.try_clone().unwrap();
        assert_eq!(flags(plain.as_raw_handle()), 0);
        refused(&config, plain.as_raw_handle(), true);

        let mut read_only = null_mut();
        // SAFETY: a live source handle and a writable output.
        assert_ne!(
            unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    guard.file.as_raw_handle(),
                    GetCurrentProcess(),
                    &mut read_only,
                    FILE_GENERIC_READ,
                    TRUE,
                    0,
                )
            },
            0
        );
        // SAFETY: the duplication transfers the handle to us.
        let read_only = unsafe { OwnedHandle::from_raw_handle(read_only) };
        refused(&config, read_only.as_raw_handle(), true);

        let attributes = inheritable(&open_shared(
            &config.launch_path(),
            FILE_READ_ATTRIBUTES,
            SHARE_ALL,
        ));
        refused(&config, attributes.as_raw_handle(), true);

        // SAFETY: an unnamed manual-reset event.
        let event = unsafe { CreateEventW(null(), TRUE, 0, null()) };
        assert!(!event.is_null());
        // SAFETY: the creation transfers the handle to us.
        let event = unsafe { OwnedHandle::from_raw_handle(event) };
        let raw = event.as_raw_handle();
        // SAFETY: a live handle.
        assert_ne!(
            unsafe { SetHandleInformation(raw, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) },
            0
        );
        refused(&config, raw, false);
        // SAFETY: a live event; a zero timeout only queries.
        unsafe {
            assert_ne!(SetEvent(raw), 0);
            assert_eq!(WaitForSingleObject(raw, 0), WAIT_OBJECT_0);
        }

        let protected = inheritable(&guard.file);
        let raw = protected.as_raw_handle();
        let protect = |value| {
            // SAFETY: a live handle.
            let ok = unsafe { SetHandleInformation(raw, HANDLE_FLAG_PROTECT_FROM_CLOSE, value) };
            assert_ne!(ok, 0);
        };
        protect(HANDLE_FLAG_PROTECT_FROM_CLOSE);
        refused(&config, raw, true);
        protect(0);

        // Another stream of the same file: the identity matches and the exclusive guard
        // still blocks the probes, but this handle holds none of that exclusion.
        let mut stream = config.launch_path().into_os_string();
        stream.push(":k1");
        let stream = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(SHARE_ALL)
            .open(stream)
            .unwrap();
        let stream = inheritable(&stream);
        refused(&config, stream.as_raw_handle(), true);

        let lifetime = inheritable(&open_shared(&config.lifetime_path(), READ_WRITE, SHARE_ALL));
        refused(&config, lifetime.as_raw_handle(), true);

        drop((guard, plain, read_only, attributes, protected, stream));
        let shared = inheritable(&open_shared(
            &config.launch_path(),
            READ_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
        ));
        refused(&config, shared.as_raw_handle(), true);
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
