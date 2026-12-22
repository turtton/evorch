//! Whether a process id names a process, for the checks whether another core still owns a run or
//! a session directory (ADR 0053, "core-alive checks"). Linux reads `/proc`; macOS has none and asks
//! the kernel with a null signal, where a refusal (`EPERM`) still means that the process exists.
//! Either way a zombie counts as existing, and pid 0 never names a core.

/// Whether `pid` names a process now.
pub(super) fn process_exists(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        pid != 0 && std::path::Path::new("/proc").join(pid.to_string()).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Some(pid) = i32::try_from(pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        else {
            return false;
        };
        match rustix::process::test_kill_process(pid) {
            Ok(()) => true,
            Err(error) => error == rustix::io::Errno::PERM,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given: this process, its parent, pid 1, pid 0 and a pid beyond any process
    // When: each is checked
    // Then: the first three exist (pid 1 belongs to another user, so the refusal counts as
    //       existing) and the last two do not
    #[test]
    fn a_pid_exists_when_it_names_a_process() {
        assert!(process_exists(std::process::id()));
        assert!(process_exists(std::os::unix::process::parent_id()));
        assert!(process_exists(1));
        assert!(!process_exists(0));
        assert!(!process_exists(u32::MAX));
    }
}
