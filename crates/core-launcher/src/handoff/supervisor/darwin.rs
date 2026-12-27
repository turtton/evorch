//! The aarch64-darwin supervisor (ADR 0054 D1, "Candidate probe"). macOS has no subreaper and no
//! parent-death signal, so a forked supervisor puts the candidate in a new process group, watches
//! the core, the control pipe and the candidate on one kqueue, kills the group on the deadline,
//! control end of file, core death or the candidate's exit, and confirms the group empty (listed
//! with `proc_listpids`, the ADR 0053 D4 wait) before it reaps the candidate. A descendant that
//! left the group is not tracked (ADR 0054 gap 1).
//!
//! After fork the supervisor and the candidate use fixed stack buffers and system calls only: no
//! allocator, Rust locks, destructors, logging or runtime calls.
use super::{EXIT_DEADLINE, EXIT_FAILURE, ProbeLimits, wait};
use std::{
    ffi::CString,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

/// `PROC_PGRP_ONLY` of `<libproc.h>`.
const PROC_PGRP_ONLY: u32 = 2;
/// `SZOMB` of `<sys/proc.h>`.
const ZOMBIE: u32 = 5;
/// Group members one listing can hold. A fuller group is killed again and listed again.
const MEMBERS: usize = 1024;
/// Descriptors one listing can hold; a process with more refuses to start the probe.
const DESCRIPTORS: usize = 4096;
/// `NSIG` of `<sys/signal.h>`.
const SIGNALS: i32 = 32;
/// The supervisor's descriptors after it rearranged its own: the control pipe and the
/// candidate's output.
const CONTROL: i32 = 3;
const OUTPUT: i32 = 4;

pub(super) fn start(path: &Path, limits: ProbeLimits) -> io::Result<(OwnedFd, OwnedFd, i32)> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(io::Error::other)?;
    let args = [
        path.as_ptr(),
        c"--describe-handoff".as_ptr(),
        std::ptr::null(),
    ];
    let env: Vec<_> = std::env::vars_os()
        .map(|(mut k, v)| {
            k.push("=");
            k.push(v);
            CString::new(k.as_os_str().as_bytes()).map_err(io::Error::other)
        })
        .collect::<io::Result<_>>()?;
    let envp: Vec<_> = env
        .iter()
        .map(|s| s.as_ptr())
        .chain(std::iter::once(std::ptr::null()))
        .collect();
    let (control_read, control_write) = pipe()?;
    let (output_read, output_write) = pipe()?;
    // High duplicates avoid dup2 into 3/4 clobbering either source.
    let control = duplicate(&control_read)?;
    let output = duplicate(&output_write)?;
    let mut child_action: libc::sigaction = unsafe { std::mem::zeroed() };
    if unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut child_action) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if child_action.sa_sigaction == libc::SIG_IGN || child_action.sa_flags & libc::SA_NOCLDWAIT != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "probe supervisor must remain waitable",
        ));
    }
    let parent = unsafe { libc::getpid() };
    let original_mask = unsafe {
        let mut m = std::mem::zeroed();
        let rc = libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut m);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        m
    };
    // Block all signals across the fork so no inherited host handler can run Rust or allocator
    // code in the syscall-only child.
    let mut all: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe {
        libc::sigfillset(&mut all);
    }
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &all, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    // SAFETY: the child takes a non-returning syscall-only branch. All strings and pointer
    // arrays were allocated before fork and remain alive until exec.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let error = io::Error::last_os_error();
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &original_mask, std::ptr::null_mut());
        }
        return Err(error);
    }
    if pid == 0 {
        unsafe {
            supervise(ForkParameters {
                parent,
                control: control.as_raw_fd(),
                output: output.as_raw_fd(),
                path: path.as_ptr(),
                args: args.as_ptr(),
                env: envp.as_ptr(),
                original_mask: &original_mask,
                timeout_ms: limits.timeout.as_millis() as i64,
            })
        }
    }
    let rc =
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &original_mask, std::ptr::null_mut()) };
    if rc != 0 {
        drop(control_write);
        let _ = wait(pid);
        return Err(io::Error::from_raw_os_error(rc));
    }
    drop((control_read, output_write, control, output));
    Ok((output_read, control_write, pid))
}

/// macOS has no `pipe2`: each end is marked close-on-exec and non-blocking right after it is
/// made. A process another thread spawns in between may inherit an end; an inherited control end
/// only delays the supervisor's end-of-file to the deadline, and an inherited output end only
/// delays the host's end of file to the same deadline, after which the group is gone.
fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let ends = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&ends.0, &ends.1] {
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            || unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(ends)
}
fn duplicate(fd: &OwnedFd) -> io::Result<OwnedFd> {
    let n = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(n) })
}

struct ForkParameters {
    parent: i32,
    control: i32,
    output: i32,
    path: *const libc::c_char,
    args: *const *const libc::c_char,
    env: *const *const libc::c_char,
    original_mask: *const libc::sigset_t,
    timeout_ms: i64,
}

// SAFETY throughout: only in a forked process, fixed stack buffers and inherited valid
// pointers. Never return through Rust's forked runtime.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn supervise(parameters: ForkParameters) -> ! {
    let ForkParameters {
        parent,
        control,
        output,
        path,
        args,
        env,
        original_mask,
        timeout_ms,
    } = parameters;
    if libc::dup2(control, CONTROL) < 0 || libc::dup2(output, OUTPUT) < 0 {
        libc::_exit(EXIT_FAILURE);
    }
    close_from(OUTPUT + 1);
    for fd in 0..3 {
        libc::close(fd);
    }
    let queue = libc::kqueue();
    if queue < 0 {
        libc::_exit(EXIT_FAILURE);
    }
    // Registered first, then the parent checked: a core that died before the registration is
    // seen by `getppid`, one that dies after it by the queue.
    if !watch_exit(queue, parent) || libc::getppid() != parent {
        libc::_exit(EXIT_FAILURE);
    }
    if !add(queue, CONTROL as usize, libc::EVFILT_READ, 0) {
        libc::_exit(EXIT_FAILURE);
    }
    let child = libc::fork();
    if child < 0 {
        libc::_exit(EXIT_FAILURE);
    }
    if child == 0 {
        if libc::setpgid(0, 0) < 0 {
            libc::_exit(126);
        }
        if libc::dup2(OUTPUT, 1) < 0 || libc::dup2(OUTPUT, 2) < 0 {
            libc::_exit(126);
        }
        libc::fcntl(1, libc::F_SETFL, 0); // host enforces the bound; child writes block
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        if null < 0 || libc::dup2(null, 0) < 0 {
            libc::_exit(126);
        }
        // Reset inherited host handlers before restoring the child's mask.
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        libc::sigemptyset(&mut action.sa_mask);
        for signal in 1..SIGNALS {
            if signal != libc::SIGKILL && signal != libc::SIGSTOP {
                libc::sigaction(signal, &action, std::ptr::null_mut());
            }
        }
        close_from(3);
        libc::sigprocmask(libc::SIG_SETMASK, original_mask, std::ptr::null_mut());
        libc::execve(path, args, env);
        libc::_exit(127);
    }
    libc::close(OUTPUT);
    // Both sides set the group, so it exists whichever runs first. After the candidate's exec
    // this one fails with EACCES, which the candidate's own call already made unnecessary.
    libc::setpgid(child, child);
    // The unreaped candidate pins its pid, so this registration cannot name another process.
    let candidate_watched = watch_exit(queue, child);
    let deadline = monotonic_ms().saturating_add(timeout_ms);
    let mut exit_status = EXIT_FAILURE;
    loop {
        // Observe without reaping: the leader (even a zombie) must pin its pid and group id
        // until the group is confirmed empty, or that number could name an unrelated group
        // after reuse. Cleanup below owns the only reap.
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = libc::waitid(
            libc::P_PID,
            child as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        );
        if rc == 0 && info.si_pid == child {
            exit_status = status(&info);
            break;
        }
        if rc < 0 && *libc::__error() != libc::EINTR {
            break;
        }
        let remaining = deadline.saturating_sub(monotonic_ms());
        if remaining <= 0 {
            exit_status = EXIT_DEADLINE;
            break;
        }
        // Without the candidate's registration its exit is seen by the next `waitid` only;
        // wake at least once a second for it.
        let bound = if candidate_watched { 60_000 } else { 1_000 };
        let wait = remaining.min(bound);
        let timeout = libc::timespec {
            tv_sec: (wait / 1000) as libc::time_t,
            tv_nsec: ((wait % 1000) * 1_000_000) as libc::c_long,
        };
        let mut event: libc::kevent = std::mem::zeroed();
        let got = libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, &timeout);
        if got < 0 {
            if *libc::__error() == libc::EINTR {
                continue;
            }
            break;
        }
        if got == 0 {
            if wait == remaining {
                exit_status = EXIT_DEADLINE;
                break;
            }
            continue;
        }
        // Control end of file or the core's exit ends the probe.
        if event.filter == libc::EVFILT_READ
            || (event.filter == libc::EVFILT_PROC && event.ident == parent as usize)
        {
            break;
        }
        if event.filter == libc::EVFILT_PROC && event.ident == child as usize {
            if let Some(status) = noted_exit(child, libc::waitid) {
                exit_status = status;
            }
            break;
        }
    }
    if !empty_group(queue, child) {
        libc::_exit(EXIT_FAILURE);
    }
    let mut status = 0;
    loop {
        let rc = libc::waitpid(-1, &mut status, 0);
        if rc < 0 && *libc::__error() == libc::ECHILD {
            break;
        }
        if rc < 0 && *libc::__error() != libc::EINTR {
            libc::_exit(EXIT_FAILURE);
        }
    }
    libc::_exit(exit_status);
}

/// `waitid` as the supervisor calls it. The tests pass one that holds the status back.
type WaitId = unsafe extern "C" fn(
    libc::idtype_t,
    libc::id_t,
    *mut libc::siginfo_t,
    libc::c_int,
) -> libc::c_int;

/// The status of the candidate after its own exit note arrived. XNU posts `NOTE_EXIT` before the
/// process is a zombie, so a non-blocking wait right after the note can still find no status, and
/// with the one-shot watch spent the loop would sleep until the deadline. This wait blocks until
/// the status can be read, without reaping it: cleanup owns the only reap. `None` when the status
/// cannot be read.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn noted_exit(child: i32, waitid: WaitId) -> Option<i32> {
    loop {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let rc = waitid(
            libc::P_PID,
            child as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        );
        if rc == 0 {
            return (info.si_pid == child).then(|| status(&info));
        }
        if *libc::__error() != libc::EINTR {
            return None;
        }
    }
}

/// The supervisor's exit status for the candidate's `waitid` record.
fn status(info: &libc::siginfo_t) -> i32 {
    if info.si_code == libc::CLD_EXITED {
        match info.si_status {
            // A target's own exit must not masquerade as our deadline.
            EXIT_DEADLINE => EXIT_FAILURE,
            status => status,
        }
    } else {
        128
    }
}

/// Kills the group led by the unreaped `leader` until no other member runs. The leader is first
/// waited for until it has exited (still unreaped, so it keeps pinning the group id): a leader
/// that was forking when the group was killed may add a member that the kill did not reach, and
/// only a leader that exited can add none. After that, a listing confirms the group empty only
/// when every member it names, the leader aside, was already a zombie at the previous listing (a
/// zombie starts nothing); any other member is waited for on the queue and the group is killed
/// and listed again.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn empty_group(queue: i32, leader: i32) -> bool {
    libc::kill(-leader, libc::SIGKILL);
    loop {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            leader as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOWAIT,
        ) == 0
        {
            break;
        }
        if *libc::__error() != libc::EINTR {
            return false;
        }
    }
    let mut previous = [0 as libc::pid_t; MEMBERS];
    let mut previous_count = 0;
    loop {
        libc::kill(-leader, libc::SIGKILL);
        let mut members = [0 as libc::pid_t; MEMBERS];
        *libc::__error() = 0;
        let got = libc::proc_listpids(
            PROC_PGRP_ONLY,
            leader as u32,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as libc::c_int,
        );
        if got < 0 || (got == 0 && *libc::__error() != 0) {
            return false;
        }
        let count = got as usize / std::mem::size_of::<libc::pid_t>();
        let mut zombies = [0 as libc::pid_t; MEMBERS];
        let mut zombie_count = 0;
        let mut running = 0;
        let mut changed = count >= MEMBERS;
        for &pid in &members[..count.min(MEMBERS)] {
            if pid == 0 || pid == leader {
                continue;
            }
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            // A nonzero argument lets the kernel answer for a zombie too.
            let read =
                libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 1, (&raw mut info).cast(), size);
            if read != size {
                // Gone after the listing named it.
                changed = true;
            } else if info.pbi_status == ZOMBIE {
                changed |= !previous[..previous_count].contains(&pid);
                zombies[zombie_count] = pid;
                zombie_count += 1;
            } else if info.pbi_pgid == leader as u32 {
                running = pid;
            } else {
                // Left the group after the listing named it.
                changed = true;
            }
        }
        if running == 0 && !changed {
            return true;
        }
        if running != 0 && watch_exit(queue, running) {
            let timeout = libc::timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            let mut event: libc::kevent = std::mem::zeroed();
            libc::kevent(queue, std::ptr::null(), 0, &mut event, 1, &timeout);
        }
        previous = zombies;
        previous_count = zombie_count;
    }
}

/// Adds a one-shot exit watch for `pid`. False when it cannot be added (also when `pid` is
/// already gone).
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn watch_exit(queue: i32, pid: i32) -> bool {
    add(queue, pid as usize, libc::EVFILT_PROC, libc::NOTE_EXIT)
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn add(queue: i32, ident: usize, filter: i16, fflags: u32) -> bool {
    let change = libc::kevent {
        ident,
        filter,
        flags: libc::EV_ADD | libc::EV_ONESHOT,
        fflags,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    libc::kevent(queue, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) == 0
}

/// Closes every open descriptor from `start` up, listed by the kernel. A process with more
/// descriptors than one listing holds cannot be cleaned and exits.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn close_from(start: i32) {
    let mut fds: [libc::proc_fdinfo; DESCRIPTORS] = std::mem::zeroed();
    let size = std::mem::size_of_val(&fds) as libc::c_int;
    let got = libc::proc_pidinfo(
        libc::getpid(),
        libc::PROC_PIDLISTFDS,
        0,
        fds.as_mut_ptr().cast(),
        size,
    );
    if got <= 0 || got >= size {
        libc::_exit(EXIT_FAILURE);
    }
    let count = got as usize / std::mem::size_of::<libc::proc_fdinfo>();
    for fd in &fds[..count] {
        if fd.proc_fd >= start {
            libc::close(fd.proc_fd);
        }
    }
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn monotonic_ms() -> i64 {
    let mut time: libc::timespec = std::mem::zeroed();
    if libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) < 0 {
        libc::_exit(EXIT_FAILURE);
    }
    time.tv_sec
        .saturating_mul(1000)
        .saturating_add(time.tv_nsec / 1_000_000)
}

#[cfg(test)]
#[path = "darwin/tests.rs"]
mod tests;
