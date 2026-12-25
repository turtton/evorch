//! A private Windows byte stream. Both ends are opened by the parent and the
//! child receives only the connected handles. No pipe name is published.
//! Each pending operation waits for completion, timeout or a directional
//! shutdown. Shutdown is shared by all clones, including idle readers.
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    net::Shutdown,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    },
    process::Stdio,
    ptr::{null, null_mut},
    sync::{Arc, Mutex},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX, ReadFile,
        WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{CreateNamedPipeW, GetNamedPipeInfo, PIPE_REJECT_REMOTE_CLIENTS},
        Threading::{
            CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

fn event() -> io::Result<OwnedHandle> {
    // SAFETY: unnamed, manual-reset, initially nonsignaled, no inheritance.
    let handle = unsafe { CreateEventW(null(), 1, 0, null()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateEventW transferred ownership.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

struct Direction {
    stop: OwnedHandle,
    timeout: Mutex<Option<Duration>>,
}

impl Direction {
    fn new() -> io::Result<Self> {
        Ok(Self {
            stop: event()?,
            timeout: Mutex::new(None),
        })
    }

    fn stop(&self) -> io::Result<()> {
        // SAFETY: this event remains live through the call.
        if unsafe { SetEvent(self.stop.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

struct Inner {
    // Taking this handle on full shutdown signals EOF to the peer as soon
    // as canceled operations release their copies, even if clones remain.
    handle: Mutex<Option<Arc<OwnedHandle>>>,
    read: Direction,
    write: Direction,
}

pub struct Channel(Arc<Inner>);

impl Channel {
    pub fn pair() -> io::Result<(Self, Self)> {
        let name = format!(r"\\.\pipe\evorch-renderer-{}", uuid::Uuid::new_v4());
        let wide: Vec<_> = name.encode_utf16().chain([0]).collect();
        let server = windows_security::with_private_security(|security| {
            // SAFETY: terminated local name and security descriptor live through creation.
            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
                    PIPE_REJECT_REMOTE_CLIENTS,
                    1,
                    65536,
                    65536,
                    0,
                    security,
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the new handle is uniquely owned.
            Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
        })?;
        // One instance only. If another client got there first this open fails.
        let client = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(name)?;
        Ok((Self::from_pipe(server)?, Self::from_pipe(client.into())?))
    }

    /// Wrap a connected overlapped byte pipe, including a private duplicate
    /// of the helper's inherited stdin or stdout.
    fn from_pipe(handle: OwnedHandle) -> io::Result<Self> {
        // SAFETY: live handle and optional outputs omitted.
        if unsafe {
            GetNamedPipeInfo(
                handle.as_raw_handle(),
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Arc::new(Inner {
            handle: Mutex::new(Some(Arc::new(handle))),
            read: Direction::new()?,
            write: Direction::new()?,
        })))
    }

    /// Call at helper startup, before starting CEF or other threads. Duplicate
    /// the pipes without inheritance and detach both the CRT and Win32 streams,
    /// so a log message or a CEF subprocess cannot touch the protocol.
    pub fn take_stdio() -> io::Result<(Self, Self)> {
        let control = Self::from_pipe(io::stdin().as_handle().try_clone_to_owned()?)?;
        let frames = Self::from_pipe(io::stdout().as_handle().try_clone_to_owned()?)?;
        // SAFETY: the NUL path is terminated and no creation mode is needed.
        // _dup2 closes each original std handle and redirects its CRT fd.
        unsafe {
            let null = libc::open(c"NUL".as_ptr(), libc::O_RDWR | libc::O_NOINHERIT);
            if null < 0 {
                return Err(io::Error::other("cannot open NUL"));
            }
            let redirected = libc::dup2(null, 0) == 0 && libc::dup2(null, 1) == 0;
            libc::close(null);
            if !redirected {
                return Err(io::Error::other("cannot redirect renderer stdio"));
            }
        }
        Ok((control, frames))
    }

    fn handle(&self) -> io::Result<Arc<OwnedHandle>> {
        self.0
            .handle
            .lock()
            .unwrap()
            .clone()
            .ok_or(io::ErrorKind::BrokenPipe.into())
    }

    pub(crate) fn into_stdio(self) -> io::Result<Stdio> {
        self.handle()?.try_clone().map(Stdio::from)
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self(self.0.clone()))
    }

    pub fn read_timeout(&self) -> io::Result<Option<Duration>> {
        Ok(*self.0.read.timeout.lock().unwrap())
    }
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        *self.0.read.timeout.lock().unwrap() = timeout;
        Ok(())
    }
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        *self.0.write.timeout.lock().unwrap() = timeout;
        Ok(())
    }
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if how != Shutdown::Write {
            self.0.read.stop()?;
        }
        if how != Shutdown::Read {
            self.0.write.stop()?;
        }
        if how == Shutdown::Both {
            self.0.handle.lock().unwrap().take();
        }
        Ok(())
    }

    fn transfer(
        &self,
        direction: &Direction,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        let handle = self.handle()?;
        let pipe = handle.as_raw_handle();
        let done = event()?;
        let stop = direction.stop.as_raw_handle();
        let timeout = direction.timeout.lock().unwrap().map_or(INFINITE, |d| {
            d.as_millis().clamp(1, u128::from(INFINITE - 1)) as u32
        });
        let mut op = OVERLAPPED {
            hEvent: done.as_raw_handle(),
            ..Default::default()
        };
        let mut bytes = 0;
        // SAFETY: the handles, buffer borrowed by the caller and OVERLAPPED
        // all remain live until GetOverlappedResult confirms completion.
        unsafe {
            if WaitForSingleObject(stop, 0) == WAIT_OBJECT_0 {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if start(pipe, &mut op) == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(error);
                }
                let status = WaitForMultipleObjects(2, [op.hEvent, stop].as_ptr(), 0, timeout);
                if status != WAIT_OBJECT_0 {
                    // A completed operation may race cancellation. Always
                    // drain it before returning the borrowed buffer.
                    CancelIoEx(pipe, &op);
                    GetOverlappedResult(pipe, &op, &mut bytes, 1);
                    return Err(if status == WAIT_TIMEOUT {
                        io::ErrorKind::TimedOut
                    } else {
                        io::ErrorKind::BrokenPipe
                    }
                    .into());
                }
            }
            if GetOverlappedResult(pipe, &op, &mut bytes, 1) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(bytes as usize)
    }
}

impl Read for &Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: transfer waits for this operation before returning buf.
        match self.transfer(&self.0.read, |pipe, op| unsafe {
            ReadFile(pipe, buf.as_mut_ptr(), len, null_mut(), op)
        }) {
            Err(e)
                if e.kind() == io::ErrorKind::BrokenPipe
                    || matches!(
                        e.raw_os_error().map(|n| n as u32),
                        Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA)
                    ) =>
            {
                Ok(0)
            }
            result => result,
        }
    }
}
impl Read for Channel {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self).read(buf)
    }
}
impl Write for &Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        // SAFETY: transfer waits for this operation before returning buf.
        self.transfer(&self.0.write, |pipe, op| unsafe {
            WriteFile(pipe, buf.as_ptr(), len, null_mut(), op)
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self).write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
