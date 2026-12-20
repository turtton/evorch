//! Launch in a private Job and LPAC in the same CreateProcess call.
//! Validate both before the first instruction. No alternate launch path.
use super::stage::Stage;
use crate::{executable::system_directory, job, startup::Attributes};
use std::{
    ffi::{OsStr, OsString},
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
fn at(step: &'static str) -> impl FnOnce(io::Error) -> io::Error {
    move |e| io::Error::new(e.kind(), format!("{step}: {e}"))
}

fn environment(temp: &Path) -> io::Result<Vec<u16>> {
    let system32 = system_directory()?;
    let windows = system32.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut block = Vec::new();
    for (key, value) in [
        ("APPDATA", temp),
        ("ComSpec", &system32.join("cmd.exe")),
        ("EVORCH_SCRATCH", temp),
        ("LOCALAPPDATA", temp),
        ("PATH", system32.as_path()),
        ("SystemRoot", windows),
        ("TEMP", temp),
        ("TMP", temp),
        ("USERPROFILE", temp),
        ("windir", windows),
    ] {
        let mut pair = OsString::from(key);
        pair.push("=");
        pair.push(value);
        let units: Vec<_> = pair.encode_wide().collect();
        if units.contains(&0) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        block.extend(units);
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

fn inheritable(handle: &impl AsRawHandle) -> io::Result<OwnedHandle> {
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
            0,
            1,
            DUPLICATE_SAME_ACCESS,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedHandle::from_raw_handle(copied))
    }
}

pub(super) struct Suspended {
    pub process: OwnedHandle,
    thread: OwnedHandle,
    pub job: OwnedHandle,
    policy: Children,
    retired: std::cell::Cell<bool>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Children {
    Restricted,
    /// Observe Windows defaults without ever opting out of a restriction.
    #[cfg(test)]
    Observe,
}

pub(super) enum Program<'a> {
    Script(&'a super::shell::Shell, &'a OsStr),
    #[cfg(test)]
    Fixture(&'a super::tests::fixture::Installed),
}

impl Suspended {
    pub fn create(
        stage: &Stage,
        program: Program<'_>,
        stdin: &impl AsRawHandle,
        stdout: &impl AsRawHandle,
        stderr: &impl AsRawHandle,
    ) -> io::Result<Self> {
        Self::in_job(
            stage,
            program,
            stdin,
            stdout,
            stderr,
            job::kill_on_close()?,
            Children::Restricted,
        )
    }

    pub(super) fn in_job(
        stage: &Stage,
        program: Program<'_>,
        stdin: &impl AsRawHandle,
        stdout: &impl AsRawHandle,
        stderr: &impl AsRawHandle,
        job: OwnedHandle,
        policy: Children,
    ) -> io::Result<Self> {
        let (shell, mut line) = match program {
            Program::Script(shell, script) => (
                shell.path(),
                shell
                    .command_line(script)
                    .map_err(at("build cmd command line"))?,
            ),
            #[cfg(test)]
            Program::Fixture(fixture) => (fixture.path(), fixture.line()?),
        };
        let mut env = environment(&stage.scratch).map_err(at("build environment"))?;
        let executable: Vec<_> = shell.as_os_str().encode_wide().chain([0]).collect();
        let cwd: Vec<_> = stage.cwd.as_os_str().encode_wide().chain([0]).collect();
        let input = inheritable(stdin).map_err(at("duplicate stdin"))?;
        let output = inheritable(stdout).map_err(at("duplicate stdout"))?;
        let error = inheritable(stderr).map_err(at("duplicate stderr"))?;
        let handles = [
            input.as_raw_handle(),
            output.as_raw_handle(),
            error.as_raw_handle(),
        ];
        let jobs = [job.as_raw_handle()];
        let capabilities = stage.package.capabilities();
        let lpac = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
        let restricted = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
        let mut attrs = Attributes::new(if policy == Children::Restricted { 5 } else { 4 })
            .map_err(at("initialize startup attributes"))?;
        // SAFETY: each attribute has the corresponding Win32 layout. The
        // package, handles and payloads are retained through process creation.
        unsafe {
            attrs
                .update(
                    PROC_THREAD_ATTRIBUTE_JOB_LIST,
                    jobs.as_ptr().cast(),
                    size_of_val(&jobs),
                )
                .map_err(at("set Job list"))?;
            attrs
                .update(
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                    (&raw const capabilities).cast(),
                    size_of_val(&capabilities),
                )
                .map_err(at("set security capabilities"))?;
            attrs
                .update(
                    PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                    (&raw const lpac).cast(),
                    size_of_val(&lpac),
                )
                .map_err(at("set LPAC policy"))?;
            if policy == Children::Restricted {
                attrs
                    .update(
                        PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                        (&raw const restricted).cast(),
                        size_of_val(&restricted),
                    )
                    .map_err(at("require child-process restriction"))?;
            }
            attrs
                .update(
                    PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                    handles.as_ptr().cast(),
                    size_of_val(&handles),
                )
                .map_err(at("set inherited handle list"))?;
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        startup.StartupInfo.hStdError = handles[2];
        startup.lpAttributeList = attrs.as_ptr();
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: NUL-terminated buffers and an explicit double-NUL Unicode
        // environment. The extended startup information is live and the
        // only inheritable handles listed are the three child stdio ends.
        unsafe {
            if CreateProcessW(
                executable.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                1,
                // Use only the explicit stdio handles. CREATE_NO_WINDOW can
                // initialize a hidden console, which conflicts with the
                // restriction on creating any additional process.
                DETACHED_PROCESS
                    | CREATE_SUSPENDED
                    | EXTENDED_STARTUPINFO_PRESENT
                    | CREATE_UNICODE_ENVIRONMENT,
                env.as_mut_ptr().cast(),
                cwd.as_ptr(),
                &startup.StartupInfo,
                &mut info,
            ) == 0
            {
                return Err(at("CreateProcessW with suspended LPAC and Job")(
                    io::Error::last_os_error(),
                ));
            }
            drop(attrs);
            Ok(Self {
                process: OwnedHandle::from_raw_handle(info.hProcess),
                thread: OwnedHandle::from_raw_handle(info.hThread),
                job,
                policy,
                retired: std::cell::Cell::new(false),
            })
        }
    }

    pub(super) fn child_policy(&self) -> io::Result<u32> {
        use windows_sys::Win32::System::SystemServices::PROCESS_MITIGATION_CHILD_PROCESS_POLICY;
        let mut policy = PROCESS_MITIGATION_CHILD_PROCESS_POLICY::default();
        // SAFETY: live process handle and documented output layout for this class.
        unsafe {
            if GetProcessMitigationPolicy(
                self.process.as_raw_handle(),
                ProcessChildProcessPolicy,
                (&raw mut policy).cast(),
                size_of_val(&policy),
            ) == 0
            {
                return Err(at("read child-process restriction")(
                    io::Error::last_os_error(),
                ));
            }
            Ok(policy.Anonymous.Flags)
        }
    }

    pub fn verify(&self, stage: &Stage) -> io::Result<()> {
        // SAFETY: the child is still suspended. The owner retains both
        // handles even if verification fails and retirement is required.
        unsafe {
            let child = self;
            let mut member = 0;
            if IsProcessInJob(
                child.process.as_raw_handle(),
                child.job.as_raw_handle(),
                &mut member,
            ) == 0
            {
                return Err(at("IsProcessInJob")(io::Error::last_os_error()));
            }
            if member == 0 {
                return Err(io::Error::other("child not in sandbox job"));
            }
            let bits = child.child_policy()?;
            // NoChildProcessCreation, without audit-only or secure child exceptions.
            if self.policy == Children::Restricted && bits != 1 {
                return Err(io::Error::other(format!(
                    "unexpected child policy {bits:#x}"
                )));
            }
            #[cfg(test)]
            if self.policy == Children::Observe {
                let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                if QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw mut limits).cast(),
                    size_of_val(&limits) as u32,
                    null_mut(),
                ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let limits = limits.BasicLimitInformation;
                eprintln!(
                    "effective child policy={bits:#x}, Job flags={:#x}, process limit={}",
                    limits.LimitFlags, limits.ActiveProcessLimit
                );
            }
            stage
                .package
                .verify(&child.process)
                .map_err(at("verify LPAC token"))?;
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
                _ => return Err(io::Error::last_os_error()),
            }
            if GetExitCodeProcess(self.process.as_raw_handle(), &mut code) == 0 {
                return Err(io::Error::last_os_error());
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
                return Err(io::Error::last_os_error());
            }
            self.wait(deadline.saturating_duration_since(Instant::now()))?;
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
                    return Err(io::Error::last_os_error());
                }
                if data.ActiveProcesses == 0 {
                    self.retired.set(true);
                    return Ok(());
                }
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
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
fn profile_variables_are_built_only_from_scratch() {
    let scratch = Path::new(r"C:\private\作業 temp");
    let env = environment(scratch).unwrap();
    assert!(env.ends_with(&[0, 0]));
    let block = String::from_utf16(&env).unwrap();
    let vars: Vec<_> = block
        .split('\0')
        .filter_map(|v| v.split_once('='))
        .collect();
    let mut aliases = Vec::new();
    for (name, value) in vars {
        match name {
            "PATH" | "SystemRoot" | "windir" => (),
            "ComSpec" => assert_eq!(
                Path::new(value),
                system_directory().unwrap().join("cmd.exe")
            ),
            _ => {
                assert_eq!(value, scratch.to_str().unwrap());
                aliases.push(name);
            }
        }
    }
    assert_eq!(
        aliases,
        [
            "APPDATA",
            "EVORCH_SCRATCH",
            "LOCALAPPDATA",
            "TEMP",
            "TMP",
            "USERPROFILE"
        ]
    );
}
