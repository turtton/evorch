//! The installed Windows renderer. Job membership controls lifetime; the CEF
//! bootstrap separately supplies the Chromium sandbox for untrusted pages.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;
use windows_security::{
    create_file, ensure_private, job, open_private, validate_executable, validate_library,
};
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE},
    Storage::FileSystem::{CREATE_NEW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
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

/// The profile is retained on unconfirmed launch or shutdown. The shared
/// lease survives the GUI in the helper once it completes Hello.
pub struct Helper {
    job: OwnedHandle,
    child: Child,
    profile: PathBuf,
    lease: File,
    _root: File,
}

impl Helper {
    pub fn launch(config: &Path, stdin: Stdio, stdout: Stdio) -> io::Result<Self> {
        let exe = std::env::current_exe()?.with_file_name("evorch-renderer.exe");
        validate_executable(&exe)?;
        for name in ["evorch-renderer.dll", "libcef.dll"] {
            validate_library(&exe.with_file_name(name))?;
        }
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
            .env(
                "SystemRoot",
                std::env::var_os("SystemRoot")
                    .ok_or_else(|| io::Error::other("Missing SystemRoot"))?,
            )
            .env("TEMP", &profile)
            .env("TMP", &profile)
            .env("USERPROFILE", &profile)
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

#[cfg(test)]
mod tests {
    use super::*;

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
