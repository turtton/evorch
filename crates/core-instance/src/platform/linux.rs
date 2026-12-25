//! Linux `/proc` reads of the exec boundary, moved unchanged from `handoff` and `lib.rs`.
use std::{fs, io, os::fd::RawFd};

/// The number of threads of this process (`/proc/self/task`).
pub fn thread_count() -> io::Result<usize> {
    Ok(fs::read_dir("/proc/self/task")?.count())
}

/// Every open descriptor with its `F_GETFD` flags (`/proc/self/fd`). A descriptor closed between
/// the listing and the flag read is left out.
pub fn descriptors() -> io::Result<Vec<(i32, i32)>> {
    let names: Vec<_> = fs::read_dir("/proc/self/fd")?
        .map(|e| {
            e?.file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
                .ok_or_else(crate::unsafe_path)
        })
        .collect::<io::Result<_>>()?;
    let mut out = Vec::new();
    for fd in names {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 {
            out.push((fd, flags));
        } else if io::Error::last_os_error().raw_os_error() != Some(libc::EBADF) {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(out)
}

/// Whether the open file description behind `fd` holds an exclusive `flock`. Linux reports
/// locks of this OFD (`/proc/self/fdinfo`), not just locks of some reused PID.
pub fn holds_flock_write(fd: RawFd) -> io::Result<bool> {
    Ok(fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))?
        .lines()
        .any(|l| l.starts_with("lock:") && l.contains(" FLOCK ") && l.contains(" WRITE ")))
}
