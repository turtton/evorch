//! Windows PTY launch adapter. The portable backend cannot start suspended.
//! Job ownership, registration and reaping stay with the shared PTY owner.
use crate::process::ProcessGroup;
use portable_pty::PtySize;
use std::{
    ffi::{OsStr, OsString},
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    process::Command,
    ptr::null,
};
use windows_security::startup::{Attributes, command_line};
pub(super) use windows_security::terminal::Master;
use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::*};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

pub(super) struct Child(OwnedHandle);
impl Child {
    pub(super) fn wait(&mut self) -> io::Result<portable_pty::ExitStatus> {
        let mut code = 0;
        // SAFETY: this owner retains the process handle through both calls.
        unsafe {
            if WaitForSingleObject(self.0.as_raw_handle(), INFINITE) != WAIT_OBJECT_0
                || GetExitCodeProcess(self.0.as_raw_handle(), &mut code) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(portable_pty::ExitStatus::with_exit_code(code))
    }
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn environment(
    cmd: &Command,
    inherited: impl Iterator<Item = (OsString, OsString)>,
) -> io::Result<Vec<u16>> {
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
    let mut entries = Vec::new();
    for (name, value) in cmd.get_envs() {
        let key: Vec<_> = name.encode_wide().collect();
        if key.is_empty() || key.contains(&61) {
            return Err(invalid());
        }
        entries.push((key, value.map(OsStr::to_owned)));
    }
    // Windows preserves hidden per-drive paths such as =C:=C:\work.
    // Only inherited entries may contain a leading '='.
    for (name, value) in inherited {
        let key: Vec<_> = name.encode_wide().collect();
        if key.is_empty() || key[1..].contains(&61) {
            return Err(invalid());
        }
        entries.push((key, Some(value)));
    }
    if entries.iter().any(|(key, _)| key.len() > 32767) {
        return Err(invalid());
    }
    let mut failed = false;
    let mut compare = |a: &[u16], b: &[u16]| {
        // SAFETY: live UTF-16 slices with bounded, nonzero lengths.
        let result = unsafe {
            CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1)
        };
        failed |= result == 0;
        result.cmp(&CSTR_EQUAL)
    };
    // Stable sorting puts explicit changes (including removals) first.
    entries.sort_by(|a, b| compare(&a.0, &b.0));
    entries.dedup_by(|a, b| compare(&a.0, &b.0).is_eq());
    if failed {
        return Err(invalid());
    }
    let mut data = Vec::new();
    for (key, value) in entries {
        if let Some(value) = value {
            data.extend(key);
            data.push(61);
            data.extend(wide(&value));
        }
    }
    if data.is_empty() {
        data.push(0);
    }
    data.push(0);
    Ok(data)
}

pub(super) fn spawn(
    (cmd, inherit): (&Command, bool),
    size: PtySize,
) -> io::Result<(Child, ProcessGroup, Master)> {
    let program = cmd.get_program();
    if !Path::new(program).is_absolute()
        || !Path::new(program)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Err(invalid());
    }
    let exe = wide(program);
    let mut line = command_line(program, cmd.get_args())?;
    let env = environment(cmd, inherit.then(std::env::vars_os).into_iter().flatten())?;
    let cwd = cmd.get_current_dir().map(|p| wide(p.as_os_str()));
    let master = Master::new(size.cols, size.rows)?;
    let mut attrs = Attributes::new(1)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // SAFETY: attrs drops before master. No handle inheritance or new console.
    unsafe {
        master.bind(&mut attrs, &mut startup)?;
    }
    startup.lpAttributeList = attrs.as_ptr();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: all UTF-16 buffers are terminated and live. No ordinary
    // handles are inherited. The command was checked for embedded NULs.
    let (process, _thread) = unsafe {
        if CreateProcessW(
            exe.as_ptr(),
            line.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            env.as_ptr().cast(),
            cwd.as_ref().map_or(null(), |p| p.as_ptr()),
            &startup.StartupInfo,
            &mut info,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        (
            OwnedHandle::from_raw_handle(info.hProcess),
            OwnedHandle::from_raw_handle(info.hThread),
        )
    };
    let group = ProcessGroup::assign(std::os::windows::io::AsHandle::as_handle(&process))?;
    Ok((Child(process), group, master))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStringExt;

    #[test]
    fn inherited_drive_paths_survive_overrides_and_removals() {
        let mut cmd = Command::new("test.exe");
        cmd.env("Path", "new").env_remove("temp");
        let inherited = [
            ("=C:".into(), r"C:\work".into()),
            ("PATH".into(), "old".into()),
            ("TEMP".into(), "ignored".into()),
            ("Z".into(), OsString::from_wide(&[0xd800])),
        ];
        let block = environment(&cmd, inherited.into_iter()).unwrap();
        let mut expected: Vec<u16> = "=C:=C:\\work\0Path=new\0Z=".encode_utf16().collect();
        expected.extend([0xd800, 0, 0]);
        assert_eq!(block, expected);
        cmd.env("=D:", "override");
        assert!(environment(&cmd, std::iter::empty()).is_err());
    }
}
