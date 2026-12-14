//! FIFOs for tests. `rustix::fs::mknodat` does not exist on Apple targets, `mkfifo(3)` does on
//! every Unix.
use std::{ffi::CString, os::unix::ffi::OsStrExt, path::Path};

/// Makes a FIFO at `path` that only its owner may read and write.
///
/// # Panics
/// The path holds a NUL byte, or the FIFO cannot be made.
pub(crate) fn make(path: impl AsRef<Path>) {
    let path = CString::new(path.as_ref().as_os_str().as_bytes()).unwrap();
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    let rc = unsafe { libc::mkfifo(path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());
}
