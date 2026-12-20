//! Windows PTY launch adapter. The portable backend cannot start suspended.
//! Job ownership, registration and reaping stay with the shared PTY owner.
use crate::process::ProcessGroup;
use portable_pty::PtySize;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    process::Command,
    ptr::{null, null_mut},
    sync::{Mutex, mpsc},
};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
    System::{Console::*, Pipes::CreatePipe, Threading::*},
};

fn invalid() -> io::Error {
    io::ErrorKind::InvalidInput.into()
}

fn pipe() -> io::Result<(File, File)> {
    let (mut read, mut write) = (null_mut(), null_mut());
    // SAFETY: synchronous pipe ends are returned in distinct writable slots.
    unsafe {
        if CreatePipe(&mut read, &mut write, null(), 0) == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((File::from_raw_handle(read), File::from_raw_handle(write)))
    }
}

fn coord(size: PtySize) -> io::Result<COORD> {
    if size.cols == 0 || size.rows == 0 {
        return Err(invalid());
    }
    Ok(COORD {
        X: size.cols.try_into().map_err(|_| invalid())?,
        Y: size.rows.try_into().map_err(|_| invalid())?,
    })
}
fn check(result: i32) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::other(format!("ConPTY error {result:#x}")));
    }
    Ok(())
}

pub(super) struct Master {
    output: Mutex<Option<File>>,
    input: Mutex<Option<File>>,
    // EOF in a terminal is a keystroke. Closing the last pipe instead can
    // tear down the entire console before a synchronous job has run.
    _keep_input: File,
    console: HPCON,
    // Last field. Disconnect only after unused pipe ends have closed.
    _close: mpsc::Sender<()>,
}

impl Master {
    fn new(size: PtySize) -> io::Result<Self> {
        let (input, write) = pipe()?;
        let (read, output) = pipe()?;
        let keep_input = write.try_clone()?;
        let mut console = 0;
        // SAFETY: synchronous pipes are alive until ConPTY duplicates them.
        check(unsafe {
            CreatePseudoConsole(
                coord(size)?,
                input.as_raw_handle(),
                output.as_raw_handle(),
                0,
                &mut console,
            )
        })?;
        drop(input);
        drop(output);
        let (close, rx) = mpsc::channel();
        // Older Windows versions may block in ClosePseudoConsole while the
        // final frame drains. Reserve the closer before launching any child.
        if let Err(error) = std::thread::Builder::new()
            .name("conpty-close".into())
            .spawn(move || {
                let _ = rx.recv();
                // SAFETY: only this worker closes the console, after master drop.
                unsafe {
                    ClosePseudoConsole(console);
                }
            })
        {
            drop(read);
            drop(write);
            // SAFETY: no worker or client exists and both pipes are closed.
            unsafe {
                ClosePseudoConsole(console);
            }
            return Err(error);
        }
        Ok(Self {
            output: Mutex::new(Some(read)),
            input: Mutex::new(Some(write)),
            _keep_input: keep_input,
            console,
            _close: close,
        })
    }
    pub(super) fn try_clone_reader(&self) -> io::Result<Box<dyn Read + Send>> {
        // Transfer the sole reader. An abandoned reader breaks the pipe
        // instead of leaving ConPTY blocked behind an unread duplicate.
        let read = self
            .output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(invalid)?;
        Ok(Box::new(read))
    }
    pub(super) fn take_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        let write = self
            .input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(invalid)?;
        Ok(Box::new(Input(write)))
    }
    pub(super) fn resize(&self, size: PtySize) -> io::Result<()> {
        // SAFETY: the master holds the console live until this method returns.
        check(unsafe { ResizePseudoConsole(self.console, coord(size)?) })
    }
}

struct Input(File);
impl Write for Input {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Enter in the Windows terminal input stream is CR, including when
        // the caller supplied a CRLF pair.
        let mut data = Vec::with_capacity(buf.len());
        for (i, &byte) in buf.iter().enumerate() {
            if byte == b'\n' {
                if i == 0 || buf[i - 1] != b'\r' {
                    data.push(b'\r');
                }
            } else {
                data.push(byte);
            }
        }
        self.0.write_all(&data)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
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

struct Attributes(Vec<usize>);
impl Attributes {
    fn new(console: HPCON) -> io::Result<Self> {
        let mut bytes = 0;
        // SAFETY: sizing query followed by a pointer-aligned buffer kept
        // live through process creation. The pseudoconsole attribute takes
        // the handle value itself, not a pointer to a handle.
        unsafe {
            InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut bytes);
            if bytes == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut data = vec![0usize; bytes.div_ceil(size_of::<usize>())];
            let ptr = data.as_mut_ptr().cast();
            if InitializeProcThreadAttributeList(ptr, 1, 0, &mut bytes) == 0 {
                return Err(io::Error::last_os_error());
            }
            let list = Self(data);
            if UpdateProcThreadAttribute(
                ptr,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console as _,
                size_of::<HPCON>(),
                null_mut(),
                null(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(list)
        }
    }
}
impl Drop for Attributes {
    fn drop(&mut self) {
        // SAFETY: constructed only for an initialized list.
        unsafe {
            DeleteProcThreadAttributeList(self.0.as_mut_ptr().cast());
        }
    }
}

// Quote each argument according to Windows CRT backslash and quote rules.
fn quote(line: &mut Vec<u16>, arg: &OsStr) {
    line.push(34);
    let mut slashes = 0;
    for c in arg.encode_wide() {
        if c == 92 {
            slashes += 1;
            continue;
        }
        let count = if c == 34 { slashes * 2 + 1 } else { slashes };
        line.extend(std::iter::repeat_n(92, count));
        line.push(c);
        slashes = 0;
    }
    line.extend(std::iter::repeat_n(92, slashes * 2));
    line.push(34);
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
    let mut line = Vec::new();
    quote(&mut line, program);
    for arg in cmd.get_args() {
        line.push(32);
        quote(&mut line, arg);
    }
    line.push(0);
    if line.len() > 32767 {
        return Err(invalid());
    }
    let env = environment(cmd, inherit.then(std::env::vars_os).into_iter().flatten())?;
    let cwd = cmd.get_current_dir().map(|p| wide(p.as_os_str()));
    let master = Master::new(size)?;
    let mut attrs = Attributes::new(master.console)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    // As in portable-pty, invalidate all three explicit streams. Otherwise
    // Windows can substitute the resident Core's redirected standard handles
    // for the pseudoconsole even with bInheritHandles set to FALSE.
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
    startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
    startup.lpAttributeList = attrs.0.as_mut_ptr().cast();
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
    let group = ProcessGroup::new(Some(process.as_raw_handle()))?;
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
