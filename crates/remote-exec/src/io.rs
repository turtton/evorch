//! The executor's blocking I/O, each kind on its own thread behind a bounded channel, so
//! that the control runtime never waits on a file or a pipe. Nothing is written to stderr.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread;
use std::time::Duration;

use rustix::fs::OFlags;
use tokio::sync::{mpsc, watch};

use crate::protocol::{ExecFrame, FatalReason, FrameError, MAX_FRAME, encode, read_line};

pub(crate) const STDIN_THREAD: &str = "evorch-stdin";
pub(crate) const STDOUT_THREAD: &str = "evorch-stdout";
pub(crate) const LOG_THREAD: &str = "evorch-log";

const LOG_QUEUE: usize = 256;
/// The log is moved aside at start once it is larger than this.
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;

enum LogMessage {
    Line(String),
    Flush(SyncSender<()>),
}

/// The executor log. A full queue drops lines and counts them.
#[derive(Clone)]
pub(crate) struct Logger {
    queue: SyncSender<LogMessage>,
    dropped: Arc<AtomicU64>,
}

impl Logger {
    pub(crate) fn start(path: PathBuf) -> io::Result<Self> {
        let (queue, messages) = sync_channel(LOG_QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = Arc::clone(&dropped);
        thread::Builder::new()
            .name(LOG_THREAD.to_owned())
            .spawn(move || {
                if fs::symlink_metadata(&path).is_ok_and(|meta| meta.len() > LOG_ROTATE_BYTES) {
                    let _ = fs::rename(&path, path.with_extension("log.1"));
                }
                // Without a log the messages are drained and discarded.
                let mut file = OpenOptions::new()
                    .append(true)
                    .create(true)
                    .mode(0o600)
                    .custom_flags(OFlags::NOFOLLOW.bits().cast_signed())
                    .open(&path)
                    .ok();
                for message in messages {
                    match message {
                        LogMessage::Line(line) => {
                            let Some(file) = &mut file else { continue };
                            let count = lost.swap(0, Ordering::Relaxed);
                            if count > 0 {
                                let _ = writeln!(file, "{count} log lines dropped");
                            }
                            let _ = writeln!(file, "{line}");
                        }
                        LogMessage::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Self { queue, dropped })
    }

    pub(crate) fn line(&self, line: impl Into<String>) {
        if self.queue.try_send(LogMessage::Line(line.into())).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// For the two paths that end the process: waits for the queue, within `limit`.
    pub(crate) fn flush(&self, limit: Duration) {
        let (done, flushed) = sync_channel(1);
        if self.queue.try_send(LogMessage::Flush(done)).is_ok() {
            let _ = flushed.recv_timeout(limit);
        }
    }
}

/// What the input thread read.
#[derive(Debug)]
pub(crate) enum Input {
    Line(Vec<u8>),
    End,
    /// An over-long or unterminated line, or a failed read.
    Violation,
}

/// Reads stdin on a thread of its own, which nothing waits for at exit.
pub(crate) fn start_input() -> io::Result<mpsc::Receiver<Input>> {
    let (queue, input) = mpsc::channel(1);
    thread::Builder::new()
        .name(STDIN_THREAD.to_owned())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            loop {
                let read = match read_line(&mut stdin, MAX_FRAME) {
                    Ok(Some(line)) => Input::Line(line),
                    Ok(None) => Input::End,
                    Err(FrameError::Io(_)) => Input::End,
                    Err(_) => Input::Violation,
                };
                let last = !matches!(read, Input::Line(_));
                if queue.blocking_send(read).is_err() || last {
                    return;
                }
            }
        })?;
    Ok(input)
}

struct Write1 {
    line: Vec<u8>,
    written: Option<SyncSender<()>>,
}

/// Writes frames to stdout on a thread of its own. A full queue makes only the sending
/// task wait.
#[derive(Clone)]
pub(crate) struct Output {
    queue: mpsc::Sender<Write1>,
    broken: watch::Receiver<bool>,
}

impl Output {
    pub(crate) fn start() -> io::Result<Self> {
        let (queue, mut writes) = mpsc::channel::<Write1>(8);
        let (failed, broken) = watch::channel(false);
        thread::Builder::new()
            .name(STDOUT_THREAD.to_owned())
            .spawn(move || {
                let mut stdout = io::stdout().lock();
                while let Some(write) = writes.blocking_recv() {
                    if stdout
                        .write_all(&write.line)
                        .and_then(|()| stdout.flush())
                        .is_err()
                    {
                        failed.send_replace(true);
                    }
                    if let Some(written) = write.written {
                        let _ = written.send(());
                    }
                }
            })?;
        Ok(Self { queue, broken })
    }

    /// Resolves once writing to stdout has failed.
    pub(crate) async fn broken(&self) {
        let mut broken = self.broken.clone();
        let _ = broken.wait_for(|broken| *broken).await;
    }

    /// A frame over the limit is not sent; the peer gets [`ExecFrame::Fatal`] instead.
    pub(crate) async fn send(&self, frame: &ExecFrame) {
        let line = encode(frame).or_else(|_| {
            encode(&ExecFrame::Fatal {
                reason: FatalReason::Io,
            })
        });
        if let Ok(line) = line {
            let _ = self
                .queue
                .send(Write1 {
                    line,
                    written: None,
                })
                .await;
        }
    }

    /// Queues `frame` without waiting and returns once it is written or `limit` passed.
    /// Only for the panic path.
    pub(crate) fn send_last(&self, frame: &ExecFrame, limit: Duration) {
        let (written, done) = sync_channel(1);
        if let Ok(line) = encode(frame)
            && self
                .queue
                .try_send(Write1 {
                    line,
                    written: Some(written),
                })
                .is_ok()
        {
            let _ = done.recv_timeout(limit);
        }
    }

    /// Waits until everything queued before is written, within `limit`: a peer that stopped
    /// reading must not keep a finished executor alive.
    pub(crate) async fn flush(&self, limit: Duration) {
        let (written, done) = sync_channel(1);
        let flush = Write1 {
            line: Vec::new(),
            written: Some(written),
        };
        let queued = tokio::time::timeout(limit, self.queue.send(flush)).await;
        if matches!(queued, Ok(Ok(()))) {
            let _ = tokio::task::spawn_blocking(move || done.recv_timeout(limit)).await;
        }
    }
}
