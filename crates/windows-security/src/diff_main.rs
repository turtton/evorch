//! Read-only diff and replay measurement worker. Only the Windows LPAC launcher uses this binary.
#[cfg(windows)]
fn main() -> std::io::Result<()> {
    windows_security::diff_worker::run()
}

#[cfg(not(windows))]
fn main() {}
