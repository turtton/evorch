//! The darwin pieces of the product-exec fixture (ADR 0054, "Other `/proc` checks": test
//! support). Step 1 of ADR 0054: the product-exec fixture does not use them yet.
//!
//! macOS has no subreaper and no `/proc/<pid>/fd`, so the darwin reaper cannot reopen the
//! supervised process's standard-stream pipes the way the Linux one does. Instead:
//!
//! - the reaper passes the three pipes to the test over a Unix socket ([`send_fds`],
//!   [`recv_fds`], `SCM_RIGHTS`);
//! - the fixture's whole family runs in one process group, which [`Family::kill_and_confirm`]
//!   kills and confirms empty before it reaps the leader (the ADR 0053 D4 wait,
//!   [`sandbox::group::wait_until_only`]). A descendant that leaves the group is out of scope,
//!   as in ADR 0054 gap 1.
use std::{
    io,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    process::{Child, Command, ExitStatus},
    time::{Duration, Instant},
};

/// The most descriptors one message carries (the three standard streams).
pub const MAX_FDS: usize = 3;

fn cmsg_space() -> usize {
    // SAFETY: CMSG_SPACE only computes a size.
    unsafe { libc::CMSG_SPACE((MAX_FDS * std::mem::size_of::<RawFd>()) as u32) as usize }
}

/// Sends `fds` (at most [`MAX_FDS`]) with one data byte over `stream`.
///
/// # Errors
/// Too many descriptors, or `sendmsg` failed or sent nothing.
pub fn send_fds(stream: &UnixStream, fds: &[BorrowedFd<'_>]) -> io::Result<()> {
    if fds.is_empty() || fds.len() > MAX_FDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "send one to three descriptors",
        ));
    }
    let mut byte = [0_u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control = vec![0_u8; cmsg_space()];
    let payload = fds.len() * std::mem::size_of::<RawFd>();
    // SAFETY: a zeroed msghdr is valid; every pointer below refers to the locals above, which
    // outlive the call, and the control buffer has room for one header with `payload` bytes.
    let sent = unsafe {
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = libc::CMSG_SPACE(payload as u32) as _;
        let header = libc::CMSG_FIRSTHDR(&message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(payload as u32) as _;
        let data = libc::CMSG_DATA(header).cast::<RawFd>();
        for (i, fd) in fds.iter().enumerate() {
            data.add(i).write_unaligned(fd.as_raw_fd());
        }
        libc::sendmsg(stream.as_raw_fd(), &message, 0)
    };
    match sent {
        1 => Ok(()),
        -1 => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other("sendmsg sent no data byte")),
    }
}

/// Receives the descriptors one [`send_fds`] message carried, each with `FD_CLOEXEC` set
/// (macOS has no `MSG_CMSG_CLOEXEC`).
///
/// # Errors
/// `recvmsg` failed, the peer closed, the control data was cut short, or it held no
/// descriptors.
pub fn recv_fds(stream: &UnixStream) -> io::Result<Vec<OwnedFd>> {
    let mut byte = [0_u8; 1];
    let mut iov = libc::iovec {
        iov_base: byte.as_mut_ptr().cast(),
        iov_len: 1,
    };
    let mut control = vec![0_u8; cmsg_space()];
    // SAFETY: a zeroed msghdr is valid; the pointers refer to the locals above.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;
    let received = loop {
        // SAFETY: receives into the buffers described by `message`.
        let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut message, 0) };
        if n >= 0 {
            break n;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    };
    let mut fds = Vec::new();
    // SAFETY: walks the control headers the kernel wrote into `control`; each received
    // descriptor is new in this process and owned here from now on.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header).cast::<RawFd>();
                let bytes = (*header).cmsg_len as usize - (data as usize - header as usize);
                for i in 0..bytes / std::mem::size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                }
            }
            header = libc::CMSG_NXTHDR(&message, header);
        }
    }
    if received == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the peer closed",
        ));
    }
    if message.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::other("the descriptors were cut short"));
    }
    if fds.is_empty() {
        return Err(io::Error::other("the message carried no descriptors"));
    }
    for fd in &fds {
        // SAFETY: sets the flag on a descriptor owned here.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(fds)
}

/// A fixture process that leads its own process group, with everything it starts in it.
pub struct Family {
    leader: Child,
}

impl Family {
    /// Spawns `command` as the leader of a new process group.
    ///
    /// # Errors
    /// The command could not be spawned.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let leader = command.process_group(0).spawn()?;
        Ok(Self { leader })
    }

    /// The leader, whose pid is the group id.
    pub fn leader(&mut self) -> &mut Child {
        &mut self.leader
    }

    /// The process group id.
    pub fn pgid(&self) -> u32 {
        self.leader.id()
    }

    /// Kills the whole group, waits for the leader's exit **without** reaping it (its unreaped
    /// pid keeps the group id reserved), waits until it is the only member left, and only then
    /// reaps it.
    ///
    /// The group wait has no deadline of its own that a test could hit: a family that never
    /// empties is a hang, which the test runner bounds (`.config/nextest.toml`).
    ///
    /// # Errors
    /// The group could not be signalled or observed.
    pub fn kill_and_confirm(mut self) -> io::Result<ExitStatus> {
        let pgid = self.pgid();
        let group = libc::pid_t::try_from(pgid).map_err(io::Error::other)?;
        // SAFETY: signals the family's own group.
        if unsafe { libc::killpg(group, libc::SIGKILL) } < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        wait_exited_unreaped(group)?;
        let unbounded = Instant::now() + Duration::from_secs(365 * 24 * 3600);
        sandbox::group::wait_until_only(pgid, &[pgid], unbounded).map_err(io::Error::other)?;
        self.leader.wait()
    }
}

fn wait_exited_unreaped(pid: libc::pid_t) -> io::Result<()> {
    loop {
        // SAFETY: a zeroed siginfo is a valid output buffer.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: waits for the child's exit and leaves it a zombie (WNOWAIT).
        let waited = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if waited == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::{BufRead, BufReader, Read, Write},
        os::fd::AsFd,
        process::Stdio,
    };

    fn pipe() -> (File, File) {
        let mut fds = [-1; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) }
    }

    #[test]
    fn three_pipes_cross_a_unix_socket_and_arrive_close_on_exec() {
        let (reaper, test) = UnixStream::pair().unwrap();
        let pipes = [pipe(), pipe(), pipe()];
        send_fds(
            &reaper,
            &[pipes[0].0.as_fd(), pipes[1].0.as_fd(), pipes[2].0.as_fd()],
        )
        .unwrap();
        let received = recv_fds(&test).unwrap();
        assert_eq!(received.len(), 3);
        for (i, ((_, write), read)) in pipes.into_iter().zip(received).enumerate() {
            let flags = unsafe { libc::fcntl(read.as_raw_fd(), libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
            let mut write = write;
            write.write_all(format!("stream {i}").as_bytes()).unwrap();
            drop(write);
            let mut text = String::new();
            File::from(read).read_to_string(&mut text).unwrap();
            assert_eq!(text, format!("stream {i}"));
        }
    }

    #[test]
    fn a_closed_peer_and_a_message_without_descriptors_are_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        (&a).write_all(b"x").unwrap();
        assert!(recv_fds(&b).is_err());
        drop(a);
        assert_eq!(
            recv_fds(&b).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        let (_, write) = pipe();
        let too_many = [write.as_fd(); MAX_FDS + 1];
        assert!(send_fds(&b, &too_many).is_err());
    }

    #[test]
    fn the_family_is_confirmed_empty_before_the_leader_is_reaped() {
        use sandbox::group::{Kernel, Source};
        // A background job of a non-interactive shell gets /dev/null as stdin unless it is
        // redirected explicitly; each cat reads the test's pipe through descriptor 3, so neither
        // can end before the test closes the writer, which it holds until after the cleanup.
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                "exec 3<&0; /bin/cat <&3 >/dev/null & a=$!; \
                 /bin/cat <&3 >/dev/null & b=$!; echo \"$a $b\"; wait",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut family = Family::spawn(&mut command).unwrap();
        let writer = family.leader().stdin.take().unwrap();
        let pgid = family.pgid();
        let mut stdout = BufReader::new(family.leader().stdout.take().unwrap());
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let descendants: Vec<u32> = line
            .split_whitespace()
            .map(|pid| pid.parse().unwrap())
            .collect();
        assert_eq!(descendants.len(), 2, "{line}");

        let members = Kernel.members(pgid).unwrap();
        for pid in descendants.iter().copied().chain([pgid]) {
            assert!(
                members.contains(&pid),
                "{pid} is not in group {pgid}: {members:?}"
            );
            let process = Kernel.process(pid).unwrap().expect("a member runs");
            assert!(!process.zombie, "{pid} ended before the cleanup");
        }
        let record = sandbox::group::record_now(pgid).unwrap();

        let status = family.kill_and_confirm().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(libc::SIGKILL)
        );
        assert_eq!(
            sandbox::group::judge_now(record),
            sandbox::group::Recorded::Gone
        );
        // A killed descendant may still be listed as a zombie until launchd reaps it; nothing
        // of the group runs.
        for pid in Kernel.members(pgid).unwrap() {
            if let Some(process) = Kernel.process(pid).unwrap() {
                assert!(process.zombie, "member {pid} of group {pgid} still runs");
            }
        }
        drop(writer);
        drop(stdout);
    }
}
