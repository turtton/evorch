//! The installed Windows renderer. Job membership controls lifetime; the CEF
//! bootstrap separately supplies the Chromium sandbox for untrusted pages.
use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows_security::{
    create_file, ensure_private, identity, installation, job, open_private, validate_library,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE},
    Storage::FileSystem::{
        CREATE_NEW, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    },
    System::JobObjects::{
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
        QueryInformationJobObject, TerminateJobObject,
    },
};

const MARKER: &[u8] = b"evorch-gui-preview-profile-v1";

fn create(path: &Path) -> io::Result<File> {
    create_file(
        path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        CREATE_NEW,
    )
}

fn collect(root: &Path) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        if !entry.file_name().to_str().is_some_and(|name| {
            Uuid::parse_str(name)
                .is_ok_and(|id| id.get_version_num() == 4 && id.to_string() == name)
        }) {
            continue;
        }
        let Ok(pin) = open_private(&path) else {
            continue;
        };
        let open = |name: &str| {
            create_file(
                &path.join(name),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                OPEN_EXISTING,
            )
        };
        let Ok(lease) = open("owner.lock") else {
            continue;
        };
        if lease.try_lock().is_err() {
            continue;
        }
        let marked = |name: &str| {
            open(name).is_ok_and(|mut file| {
                let mut marker = [0u8; MARKER.len()];
                file.metadata()
                    .is_ok_and(|meta| meta.len() == MARKER.len() as u64)
                    && file.read_exact(&mut marker).is_ok()
                    && marker == MARKER
            })
        };
        if marked("marker") && marked("confirmed") {
            drop(lease);
            drop(pin);
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

// The packaging script consumes this same list. Hold every image with
// sharing limited to reads, including delayed graphics dependencies.
const CEF_LIBRARIES: &str = include_str!("windows/cef-dlls.txt");

/// Keep the bootstrap, client, loader directories and CEF libraries
/// stable through the lifetime of a GUI or Core renderer generation.
#[derive(Debug)]
pub struct RendererInstallation {
    _pins: Vec<File>,
}

impl RendererInstallation {
    pub fn pin(exe: &Path) -> io::Result<Self> {
        let (bootstrap, mut pins) = installation::pin_executable(exe)?;
        pins.push(bootstrap);
        // The stock CEF bootstrap loads the DLL with the same basename.
        // An explicit override may rename the pair but cannot alias CEF.
        let client = exe.with_extension("dll");
        let libraries = CEF_LIBRARIES.lines().map(|name| exe.with_file_name(name));
        if libraries
            .clone()
            .any(|path| installation::same_name(&client, &path).is_ok())
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        for path in std::iter::once(client).chain(libraries) {
            let library = File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?;
            identity(&library)?;
            validate_library(&path)?;
            pins.push(library);
        }
        Ok(Self { _pins: pins })
    }

    /// Use after clearing the environment. CEF needs system libraries
    /// and a private writable profile, never the parent process's secrets.
    pub fn environment(profile: &Path) -> io::Result<[(&'static str, OsString); 4]> {
        let root = std::env::var_os("SystemRoot")
            .filter(|root| Path::new(root).is_absolute())
            .ok_or_else(|| io::Error::other("Missing or invalid SystemRoot"))?;
        Ok([
            ("SystemRoot", root),
            ("TEMP", profile.into()),
            ("TMP", profile.into()),
            ("USERPROFILE", profile.into()),
        ])
    }
}

/// The profile is retained on unconfirmed launch or shutdown. The shared
/// lease survives the GUI in the helper once it completes Hello.
pub struct Helper {
    job: OwnedHandle,
    child: Child,
    profile: PathBuf,
    lease: File,
    _root: File,
    _installation: RendererInstallation,
}

impl Helper {
    pub fn launch(config: &Path, stdin: Stdio, stdout: Stdio) -> io::Result<Self> {
        let exe = installation::renderer_for(&std::env::current_exe()?);
        let installation = RendererInstallation::pin(&exe)?;
        let root = config.canonicalize()?.join("gui-preview-profiles");
        ensure_private(&root)?;
        let root_pin = open_private(&root)?;
        collect(&root)?;
        let profile = root.join(Uuid::new_v4().to_string());
        ensure_private(&profile)?;
        let lease = create(&profile.join("owner.lock"))?;
        lease.lock_shared()?;
        create(&profile.join("marker"))?.write_all(MARKER)?;
        let mut command = Command::new(&exe);
        command
            .arg("--cache-dir")
            .arg(&profile)
            .current_dir(&profile)
            .env_clear()
            .envs(RendererInstallation::environment(&profile)?)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(Stdio::null());
        job::apply_launch_policy(&mut command);
        let mut child = command.spawn()?;
        let job = match job::assign(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            job,
            child,
            profile,
            lease,
            _root: root_pin,
            _installation: installation,
        })
    }

    pub fn confirm(&self) -> io::Result<()> {
        create(&self.profile.join("confirmed"))?.write_all(MARKER)
    }

    /// Allow an orderly exit, then stop any remaining descendants. Never
    /// remove an active profile merely because the browser process exited.
    pub fn stop(mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(3);
        while self.child.try_wait()?.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let handle = self.job.as_raw_handle();
        // SAFETY: the job is exclusively owned until this function returns.
        if unsafe { TerminateJobObject(handle, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            // SAFETY: valid job and a fixed size output matching this class.
            if unsafe {
                QueryInformationJobObject(
                    handle,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of_val(&info) as u32,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            if info.ActiveProcesses == 0 {
                break;
            }
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.child.wait()?;
        drop(self.lease);
        match fs::remove_dir_all(&self.profile) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

/// A verified local preview held against replacement during the desktop handoff.
pub struct ExternalPage {
    path: PathBuf,
    _directory: File,
    _page: File,
}

/// Keep the page for the asynchronous reader. The name and extension are
/// generated here, never taken from the title or the model. Mark generated
/// HTML as Internet content and refuse filesystems without zone streams.
pub fn prepare_external_page(base: &Path, html: &[u8]) -> io::Result<ExternalPage> {
    let dir = base.join(format!("evorch-{}", Uuid::new_v4()));
    windows_security::create_private(&dir)?;
    let directory = open_private(&dir)?;
    let path = dir.join("page.html");
    let mut file = create_file(
        &path,
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ,
        CREATE_NEW,
    )?;
    file.write_all(html)?;
    file.flush()?;
    let id = windows_security::identity(&file)?;
    drop(file);
    let mut zone = File::create_new(dir.join("page.html:Zone.Identifier"))?;
    zone.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n")?;
    drop(zone);
    let page = create_file(&path, GENERIC_READ, FILE_SHARE_READ, OPEN_EXISTING)?;
    if windows_security::identity(&page)? != id {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(ExternalPage {
        path,
        _directory: directory,
        _page: page,
    })
}

impl ExternalPage {
    pub fn open(self) -> io::Result<()> {
        use std::{os::windows::ffi::OsStrExt, ptr::null};
        use windows_sys::Win32::{
            System::Com::*,
            UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        };
        let path: Vec<_> = self.path.as_os_str().encode_wide().chain([0]).collect();
        let verb: Vec<_> = "open\0".encode_utf16().collect();
        // SAFETY: this is the dedicated desktop worker. The initialized apartment,
        // pinned file and terminated strings live through the synchronous call.
        unsafe {
            let code = CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32);
            if code < 0 {
                return Err(io::Error::other(format!(
                    "COM initialization failed ({code:#x})"
                )));
            }
            let result = ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                path.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            );
            CoUninitialize();
            if result as isize <= 32 {
                return Err(io::Error::other(format!(
                    "Windows rejected the HTML handoff ({})",
                    result as isize
                )));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_secondary_renderer_libraries_and_refuse_a_replaced_one() -> io::Result<()> {
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
            .join(Uuid::new_v4().to_string());
        ensure_private(&dir)?;
        let exe = dir.join("evorch-renderer.exe");
        fs::write(&exe, b"inert")?;
        for name in std::iter::once("evorch-renderer.dll").chain(CEF_LIBRARIES.lines()) {
            fs::write(dir.join(name), b"inert")?;
        }
        let secondary = dir.join("vk_swiftshader.dll");
        let pins = RendererInstallation::pin(&exe)?;
        assert!(fs::write(&secondary, b"changed").is_err());
        assert!(fs::remove_file(&secondary).is_err());
        drop(pins);
        fs::remove_file(&secondary)?;
        let replacement = dir.join("replacement");
        fs::write(&replacement, b"untrusted")?;
        fs::hard_link(&replacement, &secondary)?;
        assert_eq!(
            RendererInstallation::pin(&exe).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::remove_dir_all(dir)
    }

    #[test]
    fn renamed_bootstrap_requires_its_own_distinct_pinned_client() -> io::Result<()> {
        let dir = PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap())
            .join(Uuid::new_v4().to_string());
        ensure_private(&dir)?;
        for name in CEF_LIBRARIES.lines() {
            fs::write(dir.join(name), b"inert")?;
        }
        let collision = dir.join("LibCef.exe");
        fs::write(&collision, b"inert")?;
        assert_eq!(
            RendererInstallation::pin(&collision).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let exe = dir.join("my preview.exe");
        let client = exe.with_extension("dll");
        fs::write(&exe, b"inert")?;
        fs::write(dir.join("evorch-renderer.dll"), b"unrelated")?;
        assert!(RendererInstallation::pin(&exe).is_err());
        fs::write(&client, b"inert")?;
        let installation = RendererInstallation::pin(&exe)?;
        for file in [&exe, &client] {
            assert!(fs::write(file, b"changed").is_err());
            assert!(fs::remove_file(file).is_err());
        }
        drop(installation);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn external_page_is_private_marked_and_pinned_until_handoff() -> io::Result<()> {
        let base = std::env::temp_dir();
        let page = prepare_external_page(&base, b"<h1>example</h1>")?;
        let dir = page.path.parent().unwrap().to_owned();
        assert_eq!(fs::read(&page.path)?, b"<h1>example</h1>");
        assert!(fs::read_to_string(dir.join("page.html:Zone.Identifier"))?.contains("ZoneId=3"));
        assert!(fs::remove_file(&page.path).is_err());
        drop(page);
        fs::remove_dir_all(dir)
    }

    #[test]
    fn collect_only_confirmed_profiles_after_last_owner_exits() -> io::Result<()> {
        let root = std::env::temp_dir().join(Uuid::new_v4().to_string());
        ensure_private(&root)?;
        let path = root.join(Uuid::new_v4().to_string());
        ensure_private(&path)?;
        let lease = create(&path.join("owner.lock"))?;
        lease.lock_shared()?;
        create(&path.join("marker"))?.write_all(MARKER)?;
        create(&path.join("confirmed"))?.write_all(MARKER)?;
        let unknown = root.join(Uuid::new_v4().to_string());
        ensure_private(&unknown)?;
        create(&unknown.join("owner.lock"))?;
        create(&unknown.join("marker"))?.write_all(MARKER)?;
        create(&unknown.join("confirmed"))?.write_all(b"unrecognized")?;
        collect(&root)?;
        assert!(path.exists());
        drop(lease);
        collect(&root)?;
        assert!(!path.exists());
        assert!(unknown.exists());
        fs::remove_dir_all(root)
    }
}
