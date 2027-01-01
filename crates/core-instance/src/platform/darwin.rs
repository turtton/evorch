//! macOS equivalents of the Linux signal, identity and inheritance primitives (ADR 0054 D1,
//! "Linux primitives and their macOS equivalents").
pub mod image;
pub mod lock;
pub mod process;
pub mod signals;
pub mod ticket;

use std::io;

fn cvt(value: libc::c_int) -> io::Result<libc::c_int> {
    if value == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(value)
    }
}

/// An error code returned directly (pthread and `posix_spawn` style), not through `errno`.
fn cvt_code(code: libc::c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}
