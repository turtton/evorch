//! The client's frames (RFC 6455 §5). Writing is separate from the library that reads, so
//! that when a frame is complete, and that no frame follows half of one, is ours to decide.

use std::io;

use tokio::io::{AsyncWrite, AsyncWriteExt};

pub(super) const TEXT: u8 = 0x1;
pub(super) const BINARY: u8 = 0x2;
pub(super) const CLOSE: u8 = 0x8;
pub(super) const PING: u8 = 0x9;
pub(super) const PONG: u8 = 0xa;

/// Writes one masked frame for each call.
pub(super) struct FrameWriter<W> {
    io: W,
    frame: Vec<u8>,
    /// A frame was begun and not flushed: it was abandoned or failed, and whatever came
    /// next would be read as its continuation.
    writing: bool,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub(super) fn new(io: W) -> Self {
        Self {
            io,
            frame: Vec::new(),
            writing: false,
        }
    }

    /// Whether a frame is unfinished, so that nothing more can be sent.
    pub(super) fn is_writing(&self) -> bool {
        self.writing
    }

    /// Sends `parts` as one final frame. It is sent once this returns `Ok`.
    pub(super) async fn send(&mut self, opcode: u8, parts: &[&[u8]]) -> io::Result<()> {
        if self.writing {
            return Err(io::Error::other("a frame is unfinished"));
        }
        let random = uuid::Uuid::new_v4();
        let mut mask = [0; 4];
        mask.copy_from_slice(&random.as_bytes()[..4]);
        encode(&mut self.frame, opcode, mask, parts);
        self.writing = true;
        self.io.write_all(&self.frame).await?;
        self.io.flush().await?;
        self.writing = false;
        Ok(())
    }
}

fn encode(frame: &mut Vec<u8>, opcode: u8, mask: [u8; 4], parts: &[&[u8]]) {
    let length: usize = parts.iter().map(|part| part.len()).sum();
    frame.clear();
    frame.push(0x80 | opcode);
    if length < 126 {
        frame.push(0x80 | length as u8);
    } else if let Ok(length) = u16::try_from(length) {
        frame.push(0x80 | 126);
        frame.extend_from_slice(&length.to_be_bytes());
    } else {
        frame.push(0x80 | 127);
        frame.extend_from_slice(&(length as u64).to_be_bytes());
    }
    frame.extend_from_slice(&mask);
    let start = frame.len();
    for part in parts {
        frame.extend_from_slice(part);
    }
    for (index, byte) in frame[start..].iter_mut().enumerate() {
        *byte ^= mask[index % 4];
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use tokio::io::{AsyncReadExt, DuplexStream};

    use super::*;

    /// One client frame, decoded by nothing this module shares with the writer.
    async fn decode(reader: &mut DuplexStream) -> (u8, [u8; 4], usize, Vec<u8>) {
        let first = reader.read_u8().await.unwrap();
        assert_eq!(first & 0x80, 0x80, "FIN");
        assert_eq!(first & 0x70, 0, "reserved bits");
        let second = reader.read_u8().await.unwrap();
        assert_eq!(second & 0x80, 0x80, "a client masks");
        let (width, length) = match second & 0x7f {
            126 => (2, usize::from(reader.read_u16().await.unwrap())),
            127 => (
                8,
                usize::try_from(reader.read_u64().await.unwrap()).unwrap(),
            ),
            short => (0, usize::from(short)),
        };
        let mut mask = [0; 4];
        reader.read_exact(&mut mask).await.unwrap();
        let mut payload = vec![0; length];
        reader.read_exact(&mut payload).await.unwrap();
        for index in 0..length {
            payload[index] ^= mask[index % 4];
        }
        (first & 0x0f, mask, width, payload)
    }

    #[tokio::test]
    async fn frames_have_the_wire_form_of_a_client() {
        let (near, mut far) = tokio::io::duplex(1 << 20);
        let mut writer = FrameWriter::new(near);
        let mut masks = Vec::new();
        for (length, width) in [(1, 0), (125, 0), (126, 2), (65_535, 2), (65_536, 8)] {
            let payload: Vec<u8> = (0..length).map(|i| (i % 251) as u8).collect();
            writer
                .send(BINARY, &[&payload[..1], &payload[1..]])
                .await
                .unwrap();
            let (opcode, mask, used, decoded) = decode(&mut far).await;
            assert_eq!((opcode, used), (BINARY, width), "{length}");
            assert!(decoded == payload, "{length}");
            masks.push(mask);
        }
        masks.sort_unstable();
        masks.dedup();
        assert_eq!(masks.len(), 5, "a new mask for every frame");

        let signal: &[u8] = br#"{"type":"signal","signal":"KILL"}"#;
        for (opcode, payload) in [
            (TEXT, signal),
            (PING, &[]),
            (PONG, b"echoed"),
            (CLOSE, &[0x03, 0xe8]),
        ] {
            writer.send(opcode, &[payload]).await.unwrap();
            let (decoded_opcode, _, _, decoded) = decode(&mut far).await;
            assert_eq!((decoded_opcode, decoded.as_slice()), (opcode, payload));
        }
    }

    #[derive(Default)]
    struct Held {
        written: Vec<u8>,
        delivered: Vec<u8>,
        released: bool,
        waker: Option<Waker>,
    }

    /// Delivers nothing until a flush, and no flush until it is released.
    #[derive(Clone, Default)]
    struct Buffered(Arc<Mutex<Held>>);

    impl AsyncWrite for Buffered {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().written.extend_from_slice(data);
            Poll::Ready(Ok(data.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
            let mut held = self.0.lock().unwrap();
            if !held.released {
                held.waker = Some(context.waker().clone());
                return Poll::Pending;
            }
            let written = std::mem::take(&mut held.written);
            held.delivered.extend(written);
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_frame_is_sent_only_once_it_is_flushed() {
        let io = Buffered::default();
        let mut writer = FrameWriter::new(io.clone());
        {
            let mut send = std::pin::pin!(writer.send(BINARY, &[b"data"]));
            tokio::select! {
                biased;
                _ = &mut send => panic!("sent before the flush"),
                () = std::future::ready(()) => {}
            }
            assert!(io.0.lock().unwrap().delivered.is_empty());
            let waker = {
                let mut held = io.0.lock().unwrap();
                held.released = true;
                held.waker.take().unwrap()
            };
            waker.wake();
            send.await.unwrap();
        }
        assert!(!io.0.lock().unwrap().delivered.is_empty());
        assert!(!writer.is_writing());
    }

    #[tokio::test]
    async fn nothing_follows_an_abandoned_frame() {
        let io = Buffered::default();
        let mut writer = FrameWriter::new(io.clone());
        tokio::select! {
            biased;
            _ = writer.send(BINARY, &[b"data"]) => panic!("sent before the flush"),
            () = std::future::ready(()) => {}
        }
        assert!(writer.is_writing());
        let before = io.0.lock().unwrap().written.len();
        io.0.lock().unwrap().released = true;
        writer.send(CLOSE, &[]).await.unwrap_err();
        assert_eq!(io.0.lock().unwrap().written.len(), before);
    }
}
