//! The exec fixture's copy, identity and process checks, per platform (ADR 0054 step 5).
use std::path::Path;

#[cfg(target_os = "linux")]
pub fn worker_copy(source: &Path, destination: &Path) -> std::path::PathBuf {
    super::exec_fixture::stripped_copy(source, destination)
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn worker_copy(source: &Path, destination: &Path) -> std::path::PathBuf {
    super::exec_fixture::mach_o_copy(source, destination)
}

#[cfg(target_os = "linux")]
pub fn target_identity(product: &Path) -> String {
    core_instance::handoff::elf_identity(product).unwrap()
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn target_identity(product: &Path) -> String {
    core_instance::platform::darwin::image::target_identity(product).unwrap()
}

/// Whether a process with this pid exists (after `wait`, the reaped child does not).
#[cfg(target_os = "linux")]
pub fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn process_exists(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    (unsafe { libc::kill(pid as libc::pid_t, 0) }) == 0
        || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The image the process runs now.
#[cfg(target_os = "linux")]
pub fn process_image(pid: u32) -> std::path::PathBuf {
    std::path::PathBuf::from(format!("/proc/{pid}/exe"))
}
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub fn process_image(pid: u32) -> std::path::PathBuf {
    let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: writes at most the buffer's length.
    let n = unsafe {
        libc::proc_pidpath(
            pid as libc::c_int,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    assert!(n > 0, "proc_pidpath: {}", std::io::Error::last_os_error());
    buffer.truncate(n as usize);
    std::path::PathBuf::from(
        <std::ffi::OsString as std::os::unix::ffi::OsStringExt>::from_vec(buffer),
    )
}
