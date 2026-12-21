//! A fixed program, a private kill-on-close Job and explicit stdio or a
//! pseudoconsole. Create suspended so the caller can verify the process and publish
//! the stop capability before authorizing execution.
use crate::{startup::Attributes, terminal::Master};
use std::{
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Security::SECURITY_CAPABILITIES,
    System::{
        JobObjects::*,
        Threading::*,
        WindowsProgramming::{
            PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT,
            PROCESS_CREATION_CHILD_PROCESS_RESTRICTED,
        },
    },
};
// Preserve the failing API and Win32 error without recording the script or
// environment. An error of the same kind can arise before or after launch.
pub(crate) fn at(step: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("{step}: {e}"))
}

fn inheritable(handle: &impl AsRawHandle) -> io::Result<OwnedHandle> {
    duplicate(handle, 0, DUPLICATE_SAME_ACCESS)
}

fn duplicate(handle: &impl AsRawHandle, access: u32, options: u32) -> io::Result<OwnedHandle> {
    let mut copied = null_mut();
    // SAFETY: duplicate only this borrowed stdio endpoint. The original
    // remains non-inheritable. The caller closes the duplicate after spawn.
    unsafe {
        let own = GetCurrentProcess();
        if DuplicateHandle(
            own,
            handle.as_raw_handle(),
            own,
            &mut copied,
            access,
            1,
            options,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(copied))
    }
}

pub(crate) struct Suspended {
    pub process: OwnedHandle,
    thread: OwnedHandle,
    pub job: OwnedHandle,
    pub(crate) restricted: bool,
    retired: std::cell::Cell<bool>,
}

pub(crate) enum Authority<'a> {
    Isolated {
        capabilities: &'a SECURITY_CAPABILITIES,
        restrict_children: bool,
        cpu: Option<&'a super::CpuQuota>,
    },
    TrustedHost,
}

pub(crate) struct Launch<'a> {
    pub executable: &'a Path,
    pub cwd: &'a Path,
    pub line: Vec<u16>,
    pub env: Vec<u16>,
    pub authority: Authority<'a>,
}

pub(crate) enum Streams<'a> {
    Redirected([OwnedHandle; 3]),
    Terminal(&'a Master),
}

impl Streams<'static> {
    /// Keep the original file object (including its seek position) but
    /// never pass write or delete rights, even for a read/write source.
    pub(crate) fn media(
        file: &std::fs::File,
        stdout: &impl AsRawHandle,
        stderr: &impl AsRawHandle,
    ) -> io::Result<Self> {
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
        Ok(Self::Redirected([
            duplicate(file, FILE_GENERIC_READ, 0).map_err(at("duplicate media input"))?,
            inheritable(stdout).map_err(at("duplicate stdout"))?,
            inheritable(stderr).map_err(at("duplicate stderr"))?,
        ]))
    }

    pub(crate) fn redirected(
        stdin: &impl AsRawHandle,
        stdout: &impl AsRawHandle,
        stderr: &impl AsRawHandle,
    ) -> io::Result<Self> {
        Ok(Self::Redirected([
            inheritable(stdin).map_err(at("duplicate stdin"))?,
            inheritable(stdout).map_err(at("duplicate stdout"))?,
            inheritable(stderr).map_err(at("duplicate stderr"))?,
        ]))
    }
}

impl Suspended {
    pub(crate) fn spawn(
        launch: Launch<'_>,
        streams: Streams<'_>,
        job: OwnedHandle,
    ) -> io::Result<Self> {
        let Launch {
            executable: shell,
            cwd,
            mut line,
            mut env,
            authority,
        } = launch;
        if line.last() != Some(&0) || !env.ends_with(&[0, 0]) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let executable: Vec<_> = shell.as_os_str().encode_wide().chain([0]).collect();
        let cwd: Vec<_> = cwd.as_os_str().encode_wide().chain([0]).collect();
        // Job lists are ordered outermost first. Only the last, private
        // Job is retained by the child owner as a termination capability.
        let mut jobs = Vec::new();
        if let Authority::Isolated {
            cpu: Some(quota), ..
        } = authority
        {
            jobs.extend(quota.handles());
        }
        jobs.push(job.as_raw_handle());
        let (count, restrict) = match authority {
            Authority::Isolated {
                restrict_children, ..
            } => (if restrict_children { 5 } else { 4 }, restrict_children),
            Authority::TrustedHost => (2, false),
        };
        let lpac = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
        let restricted = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
        let mut attrs = Attributes::new(count).map_err(at("initialize startup attributes"))?;
        // SAFETY: each attribute has the corresponding Win32 layout. The
        // package, handles and payloads are retained through process creation.
        unsafe {
            attrs
                .update(
                    PROC_THREAD_ATTRIBUTE_JOB_LIST,
                    jobs.as_ptr().cast(),
                    size_of_val(jobs.as_slice()),
                )
                .map_err(at("set Job list"))?;
            if let Authority::Isolated { capabilities, .. } = authority {
                attrs
                    .update(
                        PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                        std::ptr::from_ref(capabilities).cast(),
                        size_of_val(capabilities),
                    )
                    .map_err(at("set security capabilities"))?;
                attrs
                    .update(
                        PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                        (&raw const lpac).cast(),
                        size_of_val(&lpac),
                    )
                    .map_err(at("set LPAC policy"))?;
                if restrict {
                    attrs
                        .update(
                            PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                            (&raw const restricted).cast(),
                            size_of_val(&restricted),
                        )
                        .map_err(at("require child-process restriction"))?;
                }
            }
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        let handles;
        let (inherit, flags) = match &streams {
            Streams::Redirected(ends) => {
                handles = ends.each_ref().map(AsRawHandle::as_raw_handle);
                // SAFETY: the array and the three duplicate endpoints
                // outlive the attribute list's use by CreateProcessW.
                unsafe {
                    attrs
                        .update(
                            PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                            handles.as_ptr().cast(),
                            size_of_val(&handles),
                        )
                        .map_err(at("set inherited handle list"))?;
                }
                startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
                startup.StartupInfo.hStdInput = handles[0];
                startup.StartupInfo.hStdOutput = handles[1];
                startup.StartupInfo.hStdError = handles[2];
                // CREATE_NO_WINDOW may initialize a hidden console. A
                // detached launch needs only its three explicit streams.
                (1, DETACHED_PROCESS)
            }
            Streams::Terminal(master) => {
                // SAFETY: this borrow outlives attrs, with no ordinary
                // handle inheritance and no conflicting console flags.
                unsafe {
                    master.bind(&mut attrs, &mut startup)?;
                }
                (0, 0)
            }
        };
        startup.lpAttributeList = attrs.as_ptr();
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: NUL-terminated buffers and an explicit double-NUL Unicode
        // environment. The extended startup information is live and the
        // only possible inherited handles are the three redirected streams.
        unsafe {
            if CreateProcessW(
                executable.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                inherit,
                flags
                    | CREATE_SUSPENDED
                    | EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT,
                env.as_mut_ptr().cast(),
                cwd.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            ) == 0
            {
                return Err(at("CreateProcessW with suspended Job member")(
                    io::Error::last_os_error(),
                ));
            }
            drop(attrs);
            Ok(Self {
                process: OwnedHandle::from_raw_handle(info.hProcess),
                thread: OwnedHandle::from_raw_handle(info.hThread),
                job,
                restricted: restrict,
                retired: std::cell::Cell::new(false),
            })
        }
    }

    pub(crate) fn verify_job(&self) -> io::Result<()> {
        self.verify_membership(self.job.as_raw_handle())
    }

    pub(crate) fn verify_cpu(&self, cpu: &super::CpuQuota) -> io::Result<()> {
        cpu.handles()
            .try_for_each(|handle| self.verify_membership(handle))
    }

    fn verify_membership(&self, job: HANDLE) -> io::Result<()> {
        // SAFETY: the child is still suspended. The owner retains both
        // handles even if verification fails and retirement is required.
        unsafe {
            let mut member = 0;
            if IsProcessInJob(self.process.as_raw_handle(), job, &mut member) == 0 {
                return Err(at("IsProcessInJob")(io::Error::last_os_error()));
            }
            if member == 0 {
                return Err(io::Error::other("child not in sandbox job"));
            }

            Ok(())
        }
    }

    pub fn resume(&self) -> io::Result<()> {
        // SAFETY: this is the exact startup thread returned at creation.
        if unsafe { ResumeThread(self.thread.as_raw_handle()) } != 1 {
            return Err(io::Error::other("unexpected sandbox suspension count"));
        }
        Ok(())
    }

    pub fn wait(&self, timeout: Duration) -> io::Result<u32> {
        let mut code = 0;
        // SAFETY: the process is retained throughout both calls.
        unsafe {
            match WaitForSingleObject(
                self.process.as_raw_handle(),
                timeout.as_millis().min(u128::from(u32::MAX - 1)) as u32,
            ) {
                WAIT_OBJECT_0 => (),
                WAIT_TIMEOUT => return Err(io::ErrorKind::TimedOut.into()),
                _ => return Err(at("WaitForSingleObject")(io::Error::last_os_error())),
            }
            if GetExitCodeProcess(self.process.as_raw_handle(), &mut code) == 0 {
                return Err(at("GetExitCodeProcess")(io::Error::last_os_error()));
            }
        }
        Ok(code)
    }

    pub fn retire(&self) -> io::Result<()> {
        if self.retired.get() {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        // SAFETY: the retained Job is private to this command. Test the
        // kernel count rather than inferring tree exit from the leader.
        unsafe {
            if TerminateJobObject(self.job.as_raw_handle(), 1) == 0 {
                return Err(at("TerminateJobObject")(io::Error::last_os_error()));
            }
            self.wait(deadline.saturating_duration_since(Instant::now()))
                .map_err(at("wait for Job leader"))?;
            loop {
                let mut data = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                if QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectBasicAccountingInformation,
                    (&raw mut data).cast(),
                    size_of_val(&data) as u32,
                    null_mut(),
                ) == 0
                {
                    return Err(at("QueryInformationJobObject")(io::Error::last_os_error()));
                }
                if data.ActiveProcesses == 0 {
                    self.retired.set(true);
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("Job still has {} active processes", data.ActiveProcesses),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

impl Drop for Suspended {
    fn drop(&mut self) {
        if self.retired.get() {
            return;
        }
        // Even a failed membership check must not strand a suspended child.
        // The job's final handle remains the fallback on abrupt parent death.
        // SAFETY: only the child owned by this object is affected.
        unsafe {
            TerminateJobObject(self.job.as_raw_handle(), 1);
            if WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_TIMEOUT {
                TerminateProcess(self.process.as_raw_handle(), 1);
                WaitForSingleObject(self.process.as_raw_handle(), 5000);
            }
        }
    }
}

#[test]
fn media_stdin_keeps_the_file_cursor_but_drops_write_access() {
    use std::{
        fs::File,
        io::{Read, Seek, Write},
    };
    let mut original = tempfile::tempfile().unwrap();
    original.write_all(b"seekable").unwrap();
    original.rewind().unwrap();
    let (_output, stdout) = io::pipe().unwrap();
    let (_error, stderr) = io::pipe().unwrap();
    let Streams::Redirected([stdin, _, _]) = Streams::media(&original, &stdout, &stderr).unwrap()
    else {
        unreachable!()
    };
    let mut inherited = File::from(stdin);
    assert_eq!(
        inherited.write(b"alter").unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    let mut text = String::new();
    inherited.read_to_string(&mut text).unwrap();
    assert_eq!(text, "seekable");
    assert_eq!(original.stream_position().unwrap(), 8);
    inherited.rewind().unwrap();
    assert_eq!(original.stream_position().unwrap(), 0);
}
