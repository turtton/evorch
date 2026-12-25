//! What the boundary reads about this or another process, from the kernel instead of `/proc`.
use super::cvt;
use std::{ffi::CStr, io, mem, os::fd::RawFd};

/// The number of threads of this process (`proc_pidinfo(PROC_PIDTASKINFO).pti_threadnum`), the
/// equivalent of counting `/proc/self/task`.
///
/// # Errors
/// The kernel did not answer.
pub fn thread_count() -> io::Result<usize> {
    let size = mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: a zeroed `proc_taskinfo` is a valid output buffer of `size` bytes.
    let mut info: libc::proc_taskinfo = unsafe { mem::zeroed() };
    // SAFETY: writes at most `size` bytes into `info`.
    let read = unsafe {
        libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            (&raw mut info).cast(),
            size,
        )
    };
    if read != size {
        return Err(io::Error::last_os_error());
    }
    usize::try_from(info.pti_threadnum).map_err(|_| io::Error::other("negative thread count"))
}

/// Every open descriptor of this process with its `F_GETFD` flags, the equivalent of the Linux
/// `/proc/self/fd` snapshot. A descriptor closed between the listing and the flag read is left
/// out.
///
/// # Errors
/// The kernel did not list the descriptors, or a flag read failed for another reason.
pub fn descriptors() -> io::Result<Vec<(RawFd, libc::c_int)>> {
    let entry = mem::size_of::<libc::proc_fdinfo>();
    let mut capacity = 64_usize;
    let listed = loop {
        let mut buffer: Vec<libc::proc_fdinfo> = Vec::with_capacity(capacity);
        let bytes = libc::c_int::try_from(capacity * entry)
            .map_err(|_| io::Error::other("too many descriptors to list"))?;
        // SAFETY: the buffer has room for `bytes` bytes; the kernel writes whole entries.
        let read = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                buffer.as_mut_ptr().cast(),
                bytes,
            )
        };
        if read <= 0 {
            return Err(io::Error::last_os_error());
        }
        let count = usize::try_from(read).unwrap_or(0) / entry;
        // A full buffer may have cut the list short: list again with more room.
        if count < capacity {
            // SAFETY: the kernel initialised `count` entries.
            unsafe { buffer.set_len(count) };
            break buffer;
        }
        capacity *= 2;
    };
    let mut out = Vec::with_capacity(listed.len());
    for info in listed {
        // SAFETY: F_GETFD only reads the descriptor's flags.
        let flags = unsafe { libc::fcntl(info.proc_fd, libc::F_GETFD) };
        if flags >= 0 {
            out.push((info.proc_fd, flags));
        } else if io::Error::last_os_error().raw_os_error() != Some(libc::EBADF) {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(out)
}

/// The start time of `pid`, in microseconds since the epoch (`proc_pidinfo(PROC_PIDTBSDINFO)`),
/// or `None` when no process has this pid. With the pid it tells a process from a later one that
/// reused the pid; an `exec` keeps it, as `/proc/<pid>/stat` start ticks do on Linux.
///
/// # Errors
/// The process may exist but cannot be read.
pub fn start_time(pid: u32) -> io::Result<Option<u64>> {
    let Ok(raw) = libc::c_int::try_from(pid) else {
        return Ok(None);
    };
    let size = mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: a zeroed `proc_bsdinfo` is a valid output buffer of `size` bytes.
    let mut info: libc::proc_bsdinfo = unsafe { mem::zeroed() };
    // SAFETY: writes at most `size` bytes into `info`.
    let read =
        unsafe { libc::proc_pidinfo(raw, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if read == size {
        return Ok(Some(
            info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        ));
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(None);
    }
    Err(error)
}

/// The identifier of the current boot (`sysctl kern.bootsessionuuid`), the equivalent of
/// `/proc/sys/kernel/random/boot_id`. A Seatbelt profile may deny this read; the core runs
/// without one.
///
/// # Errors
/// The read was refused or returned no identifier.
pub fn boot_session() -> io::Result<String> {
    let mut buffer = [0_u8; 64];
    let mut length = buffer.len();
    // SAFETY: the name is NUL-terminated; the kernel writes at most `length` bytes.
    cvt(unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    })?;
    let text = CStr::from_bytes_until_nul(&buffer[..length.min(buffer.len())])
        .ok()
        .and_then(|text| text.to_str().ok())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| io::Error::other("kern.bootsessionuuid is empty"))?;
    Ok(text.to_owned())
}
