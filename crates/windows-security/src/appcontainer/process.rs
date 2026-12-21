//! The LPAC path always supplies an explicit package, opts out of the
//! ALL APPLICATION PACKAGES grant and verifies the suspended process.
use super::stage::Stage;
pub(super) use crate::job::suspended::Suspended;
use crate::{
    executable::system_directory,
    job,
    job::suspended::{Authority, Launch, Streams, at},
};
use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, OwnedHandle},
    },
    path::Path,
};
#[cfg(test)]
use windows_sys::Win32::System::JobObjects::*;
use windows_sys::Win32::System::Threading::*;
fn environment(temp: &Path, cargo_offline: bool) -> io::Result<Vec<u16>> {
    let system32 = system_directory()?;
    let windows = system32.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut block = Vec::new();
    let cmd = system32.join("cmd.exe");
    let mut values: Vec<_> = [
        ("APPDATA", temp),
        ("ComSpec", cmd.as_path()),
        ("EVORCH_SCRATCH", temp),
        ("LOCALAPPDATA", temp),
        ("PATH", system32.as_path()),
        ("SystemRoot", windows),
        ("TEMP", temp),
        ("TMP", temp),
        ("USERPROFILE", temp),
        ("windir", windows),
    ]
    .into_iter()
    .map(|(k, v)| (k, v.as_os_str()))
    .collect();
    if cargo_offline {
        values.push(("CARGO_NET_OFFLINE", OsStr::new("true")));
    }
    values.sort_unstable_by_key(|pair| pair.0);
    for (key, value) in values {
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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Children {
    Restricted,
    /// Observe Windows defaults without ever opting out of a restriction.
    #[cfg(test)]
    Observe,
}

pub(super) enum Program<'a> {
    Script(&'a super::shell::Image, &'a OsStr),
    Executable(&'a super::shell::Image, &'a [OsString]),
    Git(&'a super::shell::Image, &'a [OsString]),
    #[cfg(test)]
    Fixture(&'a super::tests::fixture::Installed),
}

impl Suspended {
    pub(super) fn create(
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

    pub(super) fn with_media(
        stage: &Stage,
        program: Program<'_>,
        input: &std::fs::File,
        output: &impl AsRawHandle,
        error: &impl AsRawHandle,
    ) -> io::Result<Self> {
        Self::start_isolated(
            stage,
            program,
            Streams::media(input, output, error)?,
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
        Self::start_isolated(
            stage,
            program,
            Streams::redirected(stdin, stdout, stderr)?,
            job,
            policy,
        )
    }

    pub(super) fn in_terminal(
        stage: &Stage,
        program: Program<'_>,
        master: &crate::terminal::Master,
    ) -> io::Result<Self> {
        Self::start_isolated(
            stage,
            program,
            Streams::Terminal(master),
            job::kill_on_close()?,
            Children::Restricted,
        )
    }

    fn start_isolated(
        stage: &Stage,
        program: Program<'_>,
        streams: Streams<'_>,
        job: OwnedHandle,
        policy: Children,
    ) -> io::Result<Self> {
        let (shell, line) = match program {
            Program::Script(shell, script) => (
                shell.path(),
                shell
                    .command_line(script)
                    .map_err(at("build cmd command line"))?,
            ),
            Program::Executable(image, args) => (image.path(), image.arguments(args)?),
            Program::Git(image, args) => {
                // Cap the whole worker, including pack delta chains and diff scratch.
                job::configure_private_job(&job, Some(512 << 20))?;
                (image.path(), image.arguments(args)?)
            }
            #[cfg(test)]
            Program::Fixture(fixture) => (fixture.path(), fixture.line()?),
        };
        let capabilities = stage.package.capabilities();
        Self::spawn(
            Launch {
                executable: shell,
                cwd: &stage.cwd,
                line,
                env: environment(&stage.scratch, stage.cargo_offline)
                    .map_err(at("build environment"))?,
                authority: Authority::Isolated {
                    capabilities: &capabilities,
                    restrict_children: policy == Children::Restricted,
                    cpu: stage.cpu.as_ref(),
                },
            },
            streams,
            job,
        )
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

    pub(super) fn verify(&self, stage: &Stage) -> io::Result<Option<super::ScratchOwner>> {
        self.verify_job()?;
        if let Some(cpu) = &stage.cpu {
            self.verify_cpu(cpu)?;
        }
        let child = self;
        let bits = child.child_policy()?;
        // NoChildProcessCreation, without audit-only or secure child exceptions.
        if self.restricted && bits != 1 {
            return Err(io::Error::other(format!(
                "unexpected child policy {bits:#x}"
            )));
        }
        #[cfg(test)]
        if !self.restricted {
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            // SAFETY: the Job is held through this query.
            if unsafe {
                QueryInformationJobObject(
                    self.job.as_raw_handle(),
                    JobObjectExtendedLimitInformation,
                    (&raw mut limits).cast(),
                    size_of_val(&limits) as u32,
                    std::ptr::null_mut(),
                )
            } == 0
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
            .map_err(at("verify LPAC token"))
    }
}

#[test]
fn profile_variables_are_built_only_from_scratch() {
    let scratch = Path::new(r"C:\private\作業 temp");
    let env = environment(scratch, false).unwrap();
    let offline = String::from_utf16(&environment(scratch, true).unwrap()).unwrap();
    assert_eq!(offline.matches("CARGO_NET_OFFLINE=true\0").count(), 1);
    assert_eq!(
        offline.replace("CARGO_NET_OFFLINE=true\0", ""),
        String::from_utf16(&env).unwrap()
    );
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
