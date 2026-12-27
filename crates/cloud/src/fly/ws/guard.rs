//! Checks every frame header on the way in, before the WebSocket library sees it.
//!
//! The exit of a command is proven by what follows it, so what counts as a valid frame is
//! decided here and does not depend on what the library happens to detect (RFC 6455 §5).

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, ReadBuf};

/// The longest payload of one frame.
pub(super) const MAX_FRAME: usize = 1024 * 1024;
/// The longest header of an unmasked frame.
const MAX_HEADER: usize = 10;
const CHUNK: usize = 16 * 1024;

/// A reader of a server's frames that passes on only what belongs to a valid frame: a header
/// is held back until all of it is checked, and after a violation every read fails.
pub(super) struct FrameGuard<R> {
    inner: R,
    header: [u8; MAX_HEADER],
    header_length: usize,
    /// Payload bytes of the current frame that are still to come.
    payload: usize,
    /// Checked and not yet taken.
    checked: Vec<u8>,
    taken: usize,
    chunk: Box<[u8]>,
    failed: bool,
}

impl<R> FrameGuard<R> {
    pub(super) fn new(inner: R) -> Self {
        Self {
            inner,
            header: [0; MAX_HEADER],
            header_length: 0,
            payload: 0,
            checked: Vec::new(),
            taken: 0,
            chunk: vec![0; CHUNK].into_boxed_slice(),
            failed: false,
        }
    }

    fn check(&mut self, length: usize) {
        let mut at = 0;
        while at < length {
            if self.payload > 0 {
                let take = self.payload.min(length - at);
                self.checked.extend_from_slice(&self.chunk[at..at + take]);
                self.payload -= take;
                at += take;
                continue;
            }
            self.header[self.header_length] = self.chunk[at];
            self.header_length += 1;
            at += 1;
            match payload_length(&self.header[..self.header_length]) {
                Ok(None) => {}
                Ok(Some(payload)) => {
                    self.checked
                        .extend_from_slice(&self.header[..self.header_length]);
                    self.header_length = 0;
                    self.payload = payload;
                }
                Err(()) => {
                    self.failed = true;
                    return;
                }
            }
        }
    }
}

/// The payload length of a complete valid header, `None` while bytes are missing.
fn payload_length(header: &[u8]) -> Result<Option<usize>, ()> {
    let [first, rest @ ..] = header else {
        return Ok(None);
    };
    let (fin, reserved, opcode) = (first & 0x80 != 0, first & 0x70, first & 0x0f);
    if reserved != 0 || !matches!(opcode, 0 | 1 | 2 | 8 | 9 | 10) {
        return Err(());
    }
    let control = opcode >= 8;
    if control && !fin {
        return Err(());
    }
    let [second, extended @ ..] = rest else {
        return Ok(None);
    };
    // A server never masks what it sends.
    if second & 0x80 != 0 {
        return Err(());
    }
    let short = second & 0x7f;
    if control && short > 125 {
        return Err(());
    }
    // A length must use the shortest form that holds it.
    let length = match short {
        126 => match extended {
            [high, low] => {
                let length = u16::from_be_bytes([*high, *low]);
                if length < 126 {
                    return Err(());
                }
                u64::from(length)
            }
            _ => return Ok(None),
        },
        127 => match <[u8; 8]>::try_from(extended) {
            Ok(bytes) => {
                let length = u64::from_be_bytes(bytes);
                if length <= u64::from(u16::MAX) {
                    return Err(());
                }
                // A length with the top bit set is over the limit below as well.
                length
            }
            Err(_) => return Ok(None),
        },
        length => u64::from(length),
    };
    match usize::try_from(length) {
        Ok(length) if length <= MAX_FRAME => Ok(Some(length)),
        _ => Err(()),
    }
}

fn violation() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid frame")
}

impl<R: AsyncRead + Unpin> AsyncRead for FrameGuard<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            let this = &mut *self;
            if this.taken < this.checked.len() {
                let take = (this.checked.len() - this.taken).min(buffer.remaining());
                buffer.put_slice(&this.checked[this.taken..this.taken + take]);
                this.taken += take;
                if this.taken == this.checked.len() {
                    this.checked.clear();
                    this.taken = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.failed {
                return Poll::Ready(Err(violation()));
            }
            let mut read = ReadBuf::new(&mut this.chunk);
            ready!(Pin::new(&mut this.inner).poll_read(context, &mut read))?;
            let length = read.filled().len();
            if length == 0 {
                return Poll::Ready(Ok(()));
            }
            this.check(length);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use tokio::io::AsyncReadExt;

    use super::*;

    /// Hands out one prepared piece for each read.
    struct Pieces(VecDeque<Vec<u8>>);

    impl AsyncRead for Pieces {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            if let Some(piece) = self.0.pop_front() {
                buffer.put_slice(&piece);
            }
            Poll::Ready(Ok(()))
        }
    }

    /// What passes, and whether the guard failed.
    async fn pass(pieces: Vec<Vec<u8>>) -> (Vec<u8>, bool) {
        let mut guard = FrameGuard::new(Pieces(pieces.into()));
        let mut passed = Vec::new();
        let mut buffer = [0; 7];
        loop {
            match guard.read(&mut buffer).await {
                Ok(0) => return (passed, false),
                Ok(read) => passed.extend_from_slice(&buffer[..read]),
                Err(_) => {
                    // The failure stays.
                    assert!(guard.read(&mut buffer).await.is_err());
                    return (passed, true);
                }
            }
        }
    }

    fn frame(opcode: u8, length: usize) -> Vec<u8> {
        let mut frame = vec![0x80 | opcode];
        match length {
            0..=125 => frame.push(u8::try_from(length).unwrap()),
            126..=65535 => {
                frame.push(126);
                frame.extend_from_slice(&u16::try_from(length).unwrap().to_be_bytes());
            }
            _ => {
                frame.push(127);
                frame.extend_from_slice(&(length as u64).to_be_bytes());
            }
        }
        frame.extend(std::iter::repeat_n(b'x', length));
        frame
    }

    #[tokio::test]
    async fn headers_split_into_single_bytes_pass() {
        let mut bytes = frame(2, 3);
        bytes.extend(frame(2, 300));
        bytes.extend(frame(2, 70_000));
        bytes.extend(frame(8, 0));
        let single = bytes.iter().map(|byte| vec![*byte]).collect();
        assert_eq!(pass(single).await, (bytes, false));
    }

    #[tokio::test]
    async fn only_what_precedes_a_violation_passes() {
        let valid = frame(2, 3);
        let violations: [&[u8]; 9] = [
            &[0xc2, 0x00],
            &[0x83, 0x00],
            &[0x09, 0x00],
            &[0x08, 0x02, 0x03, 0xe8],
            &[0x89, 0x7e, 0x00, 0x7e],
            &[0x82, 0x80, 0, 0, 0, 0],
            &[0x82, 0x7e, 0x00, 0x02],
            &[0x82, 0x7f, 0, 0, 0, 0, 0, 0, 0xff, 0xff],
            &[0x82, 0x7f, 0x80, 0, 0, 0, 0, 0, 0, 0],
        ];
        for violation in violations {
            let mut bytes = valid.clone();
            bytes.extend_from_slice(violation);
            bytes.extend(frame(2, 1));
            for pieces in [
                vec![bytes.clone()],
                bytes.iter().map(|b| vec![*b]).collect(),
            ] {
                assert_eq!(pass(pieces).await, (valid.clone(), true), "{violation:?}");
            }
        }
    }

    #[test]
    fn a_frame_holds_at_most_the_limit() {
        let header = |length: usize| {
            let mut header = vec![0x82, 127];
            header.extend_from_slice(&(length as u64).to_be_bytes());
            payload_length(&header)
        };
        assert_eq!(header(MAX_FRAME), Ok(Some(MAX_FRAME)));
        assert_eq!(header(MAX_FRAME + 1), Err(()));
    }
}
