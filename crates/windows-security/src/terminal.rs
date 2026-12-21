//! Shared ConPTY transport. The launcher supplies process and isolation policy.
use crate::startup::Attributes;
use std::{
    fs::File,
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle},
    ptr::{null, null_mut},
    sync::{Mutex, mpsc},
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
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

fn coord(cols: u16, rows: u16) -> io::Result<COORD> {
    if cols == 0 || rows == 0 {
        return Err(invalid());
    }
    Ok(COORD {
        X: cols.try_into().map_err(|_| invalid())?,
        Y: rows.try_into().map_err(|_| invalid())?,
    })
}
fn check(result: i32) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::other(format!("ConPTY error {result:#x}")));
    }
    Ok(())
}

pub struct Master {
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
    pub fn new(cols: u16, rows: u16) -> io::Result<Self> {
        let (input, write) = pipe()?;
        let (read, output) = pipe()?;
        let keep_input = write.try_clone()?;
        let mut console = 0;
        // SAFETY: synchronous pipes are alive until ConPTY duplicates them.
        check(unsafe {
            CreatePseudoConsole(
                coord(cols, rows)?,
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
            drop(keep_input);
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
    /// Bind the pseudoconsole without borrowing the parent console's
    /// redirected handles or inheriting any ordinary handles.
    ///
    /// # Safety
    /// Keep this master alive until the attribute list is destroyed.
    /// Use bInheritHandles=FALSE and no conflicting console creation flags.
    pub unsafe fn bind(
        &self,
        attrs: &mut Attributes,
        startup: &mut STARTUPINFOEXW,
    ) -> io::Result<()> {
        // SAFETY: caller retains this master through process creation.
        // This attribute takes the handle value itself.
        unsafe {
            attrs.update(
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                self.console as _,
                size_of::<HPCON>(),
            )?;
        }
        // Windows can otherwise substitute redirected parent streams
        // even when ordinary handle inheritance is disabled.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        Ok(())
    }

    pub fn try_clone_reader(&self) -> io::Result<Box<dyn Read + Send>> {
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
    pub fn take_writer(&self) -> io::Result<Box<dyn Write + Send>> {
        let write = self
            .input
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(invalid)?;
        Ok(Box::new(Input(write)))
    }
    pub fn resize(&self, cols: u16, rows: u16) -> io::Result<()> {
        // SAFETY: the master holds the console live until this method returns.
        check(unsafe { ResizePseudoConsole(self.console, coord(cols, rows)?) })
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
