//! WASI has synchronous pipes and no blocking thread pool. Read only at
//! runtime idle, after every ready JS call and queued response was polled.
//! Core independently enforces the deadline even during a blocked read.
use std::{
    io::{self, Read, Write},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Default)]
struct Input {
    waiter: Option<Waker>,
    chunk: Option<io::Result<Vec<u8>>>,
}
struct Reader(Arc<Mutex<Input>>);
impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut input = self.0.lock().unwrap();
        if let Some(chunk) = input.chunk.take() {
            let chunk = chunk?;
            let n = buf.remaining().min(chunk.len());
            buf.put_slice(&chunk[..n]);
            if n < chunk.len() {
                input.chunk = Some(Ok(chunk[n..].to_vec()));
            }
            return Poll::Ready(Ok(()));
        }
        input.waiter = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct Output;
impl AsyncWrite for Output {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(io::stdout().write(bytes))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(io::stdout().flush())
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll_flush(cx)
    }
}

pub(super) fn run() -> io::Result<()> {
    if std::env::vars_os().next().is_some()
        || std::fs::read_dir(".").is_ok()
        || std::fs::read_dir("/").is_ok()
    {
        return Err(io::Error::other(
            "unexpected guest access to host resources",
        ));
    }
    let input = Arc::new(Mutex::new(Input::default()));
    let reader = tokio::io::BufReader::new(Reader(input.clone()));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .on_thread_park(move || {
            let mut state = input.lock().unwrap();
            if let Some(waiter) = state.waiter.take() {
                let mut bytes = vec![0; 8192];
                state.chunk = Some(io::stdin().read(&mut bytes).map(|n| {
                    bytes.truncate(n);
                    bytes
                }));
                drop(state);
                waiter.wake();
            }
        })
        .build()?;
    tokio::task::LocalSet::new().block_on(&runtime, super::serve::serve(reader, Output))
}
