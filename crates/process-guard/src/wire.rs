//! ABI 1. Fixed 16-byte header; bounded, incrementally decoded frames.
use std::io::{self, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Instant;

pub const ABI: u16 = 1;
pub const FRAME_LIMIT: usize = 64 * 1024;
pub const LAUNCH_LIMIT: usize = 16 * 1024 * 1024;
pub const QUEUE_LIMIT: usize = 256 * 1024;
/// Descriptors one launch may hand to its target, at 3, 4, ... in order.
/// Linux's `SCM_MAX_FD`: the most one `SCM_RIGHTS` message carries.
pub const FD_LIMIT: usize = 253;
/// Room for one `SCM_RIGHTS` message of [`FD_LIMIT`] descriptors (a 16-byte
/// header and 4 bytes each), 8-byte aligned, with a word to spare.
const CONTROL_WORDS: usize = (16 + 4 * FD_LIMIT).div_ceil(8) + 1;
type Control = [u64; CONTROL_WORDS];

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchMode {
    Direct,
    Pty,
}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct LaunchRequest {
    pub mode: LaunchMode,
    pub spec: crate::LaunchSpec,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Kind {
    Hello = 1,
    LaunchChunk,
    LaunchEnd,
    Ready,
    Commit,
    ExecOk,
    SpawnError,
    RootExited,
    Wait,
    TryReap,
    Running,
    Signal,
    Ack,
    FinalStatus,
    /// The descriptors the target inherits, attached as `SCM_RIGHTS`; the
    /// payload is their count. Sent at most once, between the chunks and End.
    LaunchFds,
}
impl TryFrom<u16> for Kind {
    type Error = io::Error;
    fn try_from(n: u16) -> io::Result<Self> {
        Ok(match n {
            1 => Self::Hello,
            2 => Self::LaunchChunk,
            3 => Self::LaunchEnd,
            4 => Self::Ready,
            5 => Self::Commit,
            6 => Self::ExecOk,
            7 => Self::SpawnError,
            8 => Self::RootExited,
            9 => Self::Wait,
            10 => Self::TryReap,
            11 => Self::Running,
            12 => Self::Signal,
            13 => Self::Ack,
            14 => Self::FinalStatus,
            15 => Self::LaunchFds,
            _ => return Err(invalid("unknown guard message")),
        })
    }
}
pub fn invalid(s: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, s)
}
pub fn frame(kind: Kind, payload: &[u8]) -> io::Result<Vec<u8>> {
    if payload.len() > FRAME_LIMIT {
        return Err(invalid("guard frame too large"));
    }
    let mut b = Vec::with_capacity(16 + payload.len());
    b.extend_from_slice(b"EVOG");
    b.extend_from_slice(&ABI.to_le_bytes());
    b.extend_from_slice(&(kind as u16).to_le_bytes());
    b.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(payload);
    Ok(b)
}
#[derive(Default, Debug)]
pub struct Decoder {
    bytes: Vec<u8>,
    /// Frames decoded so far.
    decoded: u64,
    /// Descriptors that arrived with the first byte of frame number `.0`, not
    /// yet decoded. Reads stop at frame boundaries, and descriptors are taken
    /// only from a read that begins a frame, so they belong to exactly that
    /// frame, which must be a [`Kind::LaunchFds`] declaring their count.
    pending: Option<(u64, Vec<OwnedFd>)>,
    /// The descriptors of the one [`Kind::LaunchFds`] frame decoded so far.
    bound: Option<Vec<OwnedFd>>,
    launch_fds_seen: bool,
}
impl Decoder {
    pub fn push(&mut self, b: &[u8]) -> io::Result<()> {
        if self.bytes.len() + b.len() > FRAME_LIMIT * 2 + 32 {
            return Err(invalid("guard input overflow"));
        }
        self.bytes.extend_from_slice(b);
        Ok(())
    }
    pub fn next_frame(&mut self) -> io::Result<Option<(Kind, Vec<u8>)>> {
        if self.bytes.len() < 16 {
            return Ok(None);
        }
        let h = &self.bytes[..16];
        if &h[..4] != b"EVOG"
            || u16::from_le_bytes(h[4..6].try_into().unwrap()) != ABI
            || h[12..16] != [0; 4]
        {
            return Err(invalid("guard header/ABI mismatch"));
        }
        let kind = Kind::try_from(u16::from_le_bytes(h[6..8].try_into().unwrap()))?;
        let len = u32::from_le_bytes(h[8..12].try_into().unwrap()) as usize;
        if len > FRAME_LIMIT {
            return Err(invalid("guard frame length"));
        }
        if self.bytes.len() < len + 16 {
            return Ok(None);
        }
        let p = self.bytes[16..len + 16].to_vec();
        self.bytes.drain(..len + 16);
        let number = self.decoded;
        self.decoded += 1;
        let fds = match self.pending.take() {
            Some((frame, fds)) if frame == number => Some(fds),
            other => {
                self.pending = other;
                None
            }
        };
        match (kind, fds) {
            (Kind::LaunchFds, fds) => self.bind(fds, &p)?,
            (_, Some(_)) => return Err(invalid("guard descriptors outside LaunchFds")),
            (_, None) => {}
        }
        Ok(Some((kind, p)))
    }
    fn bind(&mut self, fds: Option<Vec<OwnedFd>>, payload: &[u8]) -> io::Result<()> {
        if std::mem::replace(&mut self.launch_fds_seen, true) {
            return Err(invalid("duplicate guard LaunchFds"));
        }
        let fds = fds.ok_or_else(|| invalid("guard LaunchFds without descriptors"))?;
        if usize::try_from(integer(payload)?).ok() != Some(fds.len()) {
            return Err(invalid("guard descriptor count mismatch"));
        }
        self.bound = Some(fds);
        Ok(())
    }
    /// The bytes up to the end of the first frame not yet buffered whole, and
    /// how many whole frames come before it. Zero bytes of that frame buffered
    /// means the next read begins it.
    fn boundary(&self) -> (usize, u64, bool) {
        let mut at = 0;
        let mut whole = 0;
        loop {
            let rest = self.bytes.len() - at;
            if rest < 16 {
                return (16 - rest, whole, rest == 0);
            }
            let len = u32::from_le_bytes(self.bytes[at + 8..at + 12].try_into().unwrap()) as usize;
            if len > FRAME_LIMIT {
                // next_frame reports the length; read nothing past this header.
                return (1, whole, false);
            }
            if rest < 16 + len {
                return (16 + len - rest, whole, false);
            }
            at += 16 + len;
            whole += 1;
        }
    }
    /// Reads available bytes, never past the end of the frame being read, and
    /// keeps `SCM_RIGHTS` descriptors only from a read that begins a frame. A
    /// truncated, oversized or misplaced set of descriptors is an error.
    pub fn read(&mut self, s: &mut UnixStream) -> io::Result<usize> {
        let (want, whole, begins_frame) = self.boundary();
        let mut b = [0u8; 8192];
        let mut control: Control = [0; CONTROL_WORDS];
        let mut iov = libc::iovec {
            iov_base: b.as_mut_ptr().cast(),
            iov_len: want.min(b.len()),
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = std::mem::size_of::<Control>() as _;
        let n = unsafe { libc::recvmsg(s.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut received = Vec::new();
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data = libc::CMSG_DATA(cmsg).cast::<i32>();
                    let len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    for i in 0..len / std::mem::size_of::<i32>() {
                        received.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(invalid("guard descriptors truncated"));
        }
        if received.len() > FD_LIMIT {
            return Err(invalid("too many guard descriptors"));
        }
        let n = n as usize;
        if !received.is_empty() {
            if !begins_frame || self.pending.is_some() {
                return Err(invalid("guard descriptors not at a frame start"));
            }
            self.pending = Some((self.decoded + whole, received));
        }
        self.push(&b[..n])?;
        Ok(n)
    }
    /// The descriptors of the LaunchFds frame, in order; none when there was none.
    pub fn take_fds(&mut self) -> Vec<OwnedFd> {
        self.bound.take().unwrap_or_default()
    }
    /// Whether descriptors arrived that no decoded frame has claimed yet.
    pub fn has_unbound_fds(&self) -> bool {
        self.pending.is_some()
    }
}
pub fn poll(fds: &mut [libc::pollfd], deadline: Option<Instant>) -> io::Result<()> {
    loop {
        let ms = match deadline {
            None => -1,
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "guard handshake exceeded absolute 5s deadline",
                    ));
                }
                left.as_millis().clamp(1, i32::MAX as u128) as i32
            }
        };
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, ms) };
        if r > 0 {
            return Ok(());
        }
        if r == 0 {
            continue;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}
pub fn fd(n: i32, events: i16) -> libc::pollfd {
    libc::pollfd {
        fd: n,
        events,
        revents: 0,
    }
}
pub fn send(s: &mut UnixStream, kind: Kind, p: &[u8], deadline: Option<Instant>) -> io::Result<()> {
    write_from(s, &frame(kind, p)?, 0, deadline)
}
/// Sends one [`Kind::LaunchFds`] frame with `fds` attached to its first byte.
pub fn send_fds(
    s: &mut UnixStream,
    fds: &[BorrowedFd<'_>],
    deadline: Option<Instant>,
) -> io::Result<()> {
    if fds.is_empty() || fds.len() > FD_LIMIT {
        return Err(invalid("guard descriptor count"));
    }
    let count = (fds.len() as u32).to_le_bytes();
    send_with_fds(s, Kind::LaunchFds, &count, fds, deadline)
}
fn send_with_fds(
    s: &mut UnixStream,
    kind: Kind,
    payload: &[u8],
    fds: &[BorrowedFd<'_>],
    deadline: Option<Instant>,
) -> io::Result<()> {
    send_bytes_with_fds(s, &frame(kind, payload)?, fds, deadline)
}
/// Sends `bytes` with `fds` attached to the first byte.
fn send_bytes_with_fds(
    s: &mut UnixStream,
    bytes: &[u8],
    fds: &[BorrowedFd<'_>],
    deadline: Option<Instant>,
) -> io::Result<()> {
    let size = std::mem::size_of_val(fds);
    loop {
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "guard handshake deadline",
            ));
        }
        let mut control: Control = [0; CONTROL_WORDS];
        let mut iov = libc::iovec {
            iov_base: bytes.as_ptr().cast_mut().cast(),
            iov_len: bytes.len(),
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = unsafe { libc::CMSG_SPACE(size as u32) } as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(size as u32) as _;
            let data = libc::CMSG_DATA(cmsg).cast::<i32>();
            for (i, fd) in fds.iter().enumerate() {
                data.add(i).write_unaligned(fd.as_raw_fd());
            }
        }
        let n = unsafe { libc::sendmsg(s.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
        if n > 0 {
            return write_from(s, bytes, n as usize, deadline);
        }
        if n == 0 {
            return Err(invalid("guard write zero"));
        }
        let e = io::Error::last_os_error();
        match e.kind() {
            io::ErrorKind::WouldBlock => poll(&mut [fd(s.as_raw_fd(), libc::POLLOUT)], deadline)?,
            io::ErrorKind::Interrupted => {}
            _ => return Err(e),
        }
    }
}
fn write_from(
    s: &mut UnixStream,
    bytes: &[u8],
    mut at: usize,
    deadline: Option<Instant>,
) -> io::Result<()> {
    while at < bytes.len() {
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "guard handshake deadline",
            ));
        }
        match s.write(&bytes[at..]) {
            Ok(0) => return Err(invalid("guard write zero")),
            Ok(n) => at += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                poll(&mut [fd(s.as_raw_fd(), libc::POLLOUT)], deadline)?
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
/// No poll/flush on the control-request path. An incomplete frame invalidates
/// the stream; the owner must half-close rather than retrying another request.
pub fn try_send(s: &mut UnixStream, kind: Kind, p: &[u8]) -> io::Result<()> {
    let bytes = frame(kind, p)?;
    let mut at = 0;
    while at < bytes.len() {
        match s.write(&bytes[at..]) {
            Ok(0) => return Err(invalid("guard write zero")),
            Ok(n) => at += n,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
/// Consume only immediately available bytes. A readable death fd triggers one
/// last stream read: poll's per-fd readiness snapshot is not atomic, and a
/// FinalStatus may arrive between the stream check and the death check.
pub fn try_receive(
    s: &mut UnixStream,
    d: &mut Decoder,
    death: i32,
) -> io::Result<Option<(Kind, Vec<u8>)>> {
    loop {
        if let Some(frame) = d.next_frame()? {
            return Ok(Some(frame));
        }
        match d.read(s) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "GuardLost: control EOF",
                ));
            }
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        let mut dead = fd(death, libc::POLLIN);
        if unsafe { libc::poll(&mut dead, 1, 0) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                return Ok(None);
            }
            return Err(error);
        }
        if dead.revents == 0 {
            return Ok(None);
        }
        match d.read(s) {
            Ok(n) if n > 0 => continue,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() != io::ErrorKind::WouldBlock => return Err(e),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "GuardLost: helper exited without FinalStatus",
                ));
            }
        }
    }
}
pub fn receive(
    s: &mut UnixStream,
    d: &mut Decoder,
    death: i32,
    deadline: Option<Instant>,
) -> io::Result<(Kind, Vec<u8>)> {
    receive_with_abort(s, d, death, deadline, -1)
}

pub(crate) fn launch_interrupted() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, "guard launch cancelled")
}

pub(crate) fn receive_with_abort(
    s: &mut UnixStream,
    d: &mut Decoder,
    death: i32,
    deadline: Option<Instant>,
    abort: i32,
) -> io::Result<(Kind, Vec<u8>)> {
    loop {
        if let Some(limit) = deadline
            && Instant::now() >= limit
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "guard handshake deadline",
            ));
        }
        if let Some(f) = d.next_frame()? {
            return Ok(f);
        }
        let mut fds = [
            fd(s.as_raw_fd(), libc::POLLIN),
            fd(death, libc::POLLIN),
            fd(abort, libc::POLLIN),
        ];
        poll(&mut fds, deadline)?;
        if fds[2].revents != 0 {
            return Err(launch_interrupted());
        }
        // Drain an already-sent FinalStatus before diagnosing helper death.
        if fds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 || fds[1].revents != 0 {
            match d.read(s) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "GuardLost: control EOF",
                    ));
                }
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }
        }
        if fds[1].revents != 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "GuardLost: pidfd readable",
            ));
        }
    }
}
pub fn integer(p: &[u8]) -> io::Result<i32> {
    Ok(i32::from_le_bytes(
        p.try_into().map_err(|_| invalid("guard integer length"))?,
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nonblocking_receive_retains_partial_frames_and_rejects_missing_final() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        receiver.set_nonblocking(true).unwrap();
        let mut decoder = Decoder::default();
        assert!(
            try_receive(&mut receiver, &mut decoder, -1)
                .unwrap()
                .is_none()
        );
        let bytes = frame(Kind::FinalStatus, &37i32.to_le_bytes()).unwrap();
        sender.write_all(&bytes[..9]).unwrap();
        assert!(
            try_receive(&mut receiver, &mut decoder, -1)
                .unwrap()
                .is_none()
        );
        sender.write_all(&bytes[9..]).unwrap();
        drop(sender);
        assert_eq!(
            try_receive(&mut receiver, &mut decoder, -1).unwrap(),
            Some((Kind::FinalStatus, 37i32.to_le_bytes().to_vec()))
        );
        assert_eq!(
            try_receive(&mut receiver, &mut decoder, -1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
    }
    #[test]
    fn split_frames_and_bad_lengths_are_bounded() {
        let encoded = frame(Kind::LaunchChunk, &[1, 2, 3]).unwrap();
        let mut d = Decoder::default();
        for b in &encoded[..encoded.len() - 1] {
            d.push(&[*b]).unwrap();
            assert!(d.next_frame().unwrap().is_none());
        }
        d.push(&encoded[encoded.len() - 1..]).unwrap();
        assert_eq!(
            d.next_frame().unwrap(),
            Some((Kind::LaunchChunk, vec![1, 2, 3]))
        );
        for (at, value) in [(4, 2u32), (8, FRAME_LIMIT as u32 + 1), (12, 1)] {
            let mut bad = encoded[..16].to_vec();
            bad[at..at + 4].copy_from_slice(&value.to_le_bytes());
            let mut d = Decoder::default();
            d.push(&bad).unwrap();
            assert!(d.next_frame().is_err());
        }
        assert!(frame(Kind::LaunchChunk, &vec![0; FRAME_LIMIT + 1]).is_err());
        assert!(
            Decoder::default()
                .push(&vec![0; FRAME_LIMIT * 2 + 33])
                .is_err()
        );
    }
    #[test]
    fn expired_absolute_deadline_cannot_be_reset_by_buffered_progress() {
        let (mut s, _) = UnixStream::pair().unwrap();
        let mut d = Decoder::default();
        d.push(&frame(Kind::Ready, &[]).unwrap()).unwrap();
        let expired = Instant::now()
            .checked_sub(std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            receive(&mut s, &mut d, -1, Some(expired))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            send(&mut s, Kind::Commit, &[], Some(expired))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
    }
    /// Every frame the receiver decodes until the sender's end closes, or the first error.
    fn decode_all(receiver: &mut UnixStream, decoder: &mut Decoder) -> io::Result<Vec<Kind>> {
        let mut kinds = Vec::new();
        loop {
            while let Some((kind, _)) = decoder.next_frame()? {
                kinds.push(kind);
            }
            if decoder.read(receiver)? == 0 {
                return Ok(kinds);
            }
        }
    }

    // Given: descriptors attached to a LaunchFds frame between the chunks and End / When: decoded
    // / Then: the frame owns exactly those descriptors, in order, and none is left unbound.
    #[test]
    fn descriptors_belong_to_the_launch_fds_frame_that_carried_them() {
        use std::os::fd::AsFd;
        use std::os::unix::fs::MetadataExt;
        let files = [tempfile::tempfile().unwrap(), tempfile::tempfile().unwrap()];
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        send(&mut sender, Kind::LaunchChunk, b"spec", None).unwrap();
        send_fds(&mut sender, &[files[0].as_fd(), files[1].as_fd()], None).unwrap();
        send(&mut sender, Kind::LaunchEnd, &[], None).unwrap();
        drop(sender);
        let mut decoder = Decoder::default();
        assert_eq!(
            decode_all(&mut receiver, &mut decoder).unwrap(),
            [Kind::LaunchChunk, Kind::LaunchFds, Kind::LaunchEnd]
        );
        assert!(!decoder.has_unbound_fds());
        let fds = decoder.take_fds();
        let inode = |fd: &OwnedFd| {
            std::fs::File::from(fd.try_clone().unwrap())
                .metadata()
                .unwrap()
                .ino()
        };
        assert_eq!(
            fds.iter().map(inode).collect::<Vec<_>>(),
            files
                .iter()
                .map(|f| f.metadata().unwrap().ino())
                .collect::<Vec<_>>()
        );
    }

    // Given: a bare LaunchFds frame followed by an End that carries descriptors, descriptors split
    // over the partial reads of one frame, a LaunchFds frame with no descriptors, with more than it
    // declares, a second one, and descriptors on a chunk or after End / When: decoded / Then: each
    // sequence is refused.
    #[test]
    fn descriptors_outside_one_matching_launch_fds_frame_are_refused() {
        use std::os::fd::AsFd;
        let (a, b) = (tempfile::tempfile().unwrap(), tempfile::tempfile().unwrap());
        let one = [a.as_fd()];
        let two = [a.as_fd(), b.as_fd()];
        type Sender<'a> = Box<dyn Fn(&mut UnixStream) + 'a>;
        let many = vec![a.as_fd(); 30];
        let cases: [(&str, Sender); 7] = [
            (
                // Without frame-bounded reads Linux may return both frames in one read.
                "without descriptors",
                Box::new(|s| {
                    send(s, Kind::LaunchFds, &1u32.to_le_bytes(), None).unwrap();
                    send_with_fds(s, Kind::LaunchEnd, &[], &one, None).unwrap();
                }),
            ),
            (
                "not at a frame start",
                Box::new(|s| {
                    let bytes = frame(Kind::LaunchFds, &60u32.to_le_bytes()).unwrap();
                    send_bytes_with_fds(s, &bytes[..8], &many, None).unwrap();
                    send_bytes_with_fds(s, &bytes[8..], &many, None).unwrap();
                }),
            ),
            (
                "without descriptors",
                Box::new(|s| send(s, Kind::LaunchFds, &1u32.to_le_bytes(), None).unwrap()),
            ),
            (
                "count mismatch",
                Box::new(|s| {
                    send_with_fds(s, Kind::LaunchFds, &1u32.to_le_bytes(), &two, None).unwrap()
                }),
            ),
            (
                "duplicate",
                Box::new(|s| {
                    send_fds(s, &one, None).unwrap();
                    send_fds(s, &one, None).unwrap();
                }),
            ),
            (
                "outside LaunchFds",
                Box::new(|s| send_with_fds(s, Kind::LaunchChunk, b"spec", &one, None).unwrap()),
            ),
            (
                "outside LaunchFds",
                Box::new(|s| {
                    send(s, Kind::LaunchEnd, &[], None).unwrap();
                    send_with_fds(s, Kind::Commit, &[], &one, None).unwrap();
                }),
            ),
        ];
        for (expected, write) in cases {
            let (mut sender, mut receiver) = UnixStream::pair().unwrap();
            write(&mut sender);
            drop(sender);
            let error = decode_all(&mut receiver, &mut Decoder::default()).unwrap_err();
            assert!(error.to_string().contains(expected), "{expected}: {error}");
        }
    }
}
