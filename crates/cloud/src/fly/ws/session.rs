//! The open session: one task owns both directions of the socket and decides, once, how the
//! command ended.
//!
//! `Exited` is reported only for the exit message of the command followed, with no data in
//! between, by a well-formed close 1000. Everything else is a lost transport or a kill.

use std::io;
use std::pin::{Pin, pin};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use fastwebsockets::{OpCode, Role, WebSocket};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf, ReadHalf, WriteHalf,
};
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep_until, timeout, timeout_at};

use super::control::FlyExecControl;
use super::guard::{FrameGuard, MAX_FRAME};
use super::writer::{BINARY, CLOSE, FrameWriter, PING, PONG, TEXT};
use super::{Probe, ProbeEvent};
use crate::{CloudError, ExecOutcome, ExecStream, Op};

/// The first byte of a binary message.
const STDIN: u8 = 0;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const EXIT: u8 = 3;
const STDIN_EOF: u8 = 4;

const KILL_SIGNAL: &[u8] = br#"{"type":"signal","signal":"KILL"}"#;
/// Close code 1000, as it goes on the wire.
const NORMAL_CLOSE: [u8; 2] = [0x03, 0xe8];
const NORMAL_CODE: u16 = 1000;

const MAX_SESSION_INFO: usize = 4 * 1024;
const MAX_SESSION_ID: usize = 128;
/// Held in each direction between the caller and the task, and the most one stdin frame
/// carries.
const PIPE: usize = 64 * 1024;
/// Data messages handled before the task yields, see [`read`].
const YIELD_EVERY: u32 = 16;

// Safety valves against a hang. They never make an exec succeed, and there is no event to
// wait on instead: a silent peer sends none.
const PING_EVERY: Duration = Duration::from_secs(30);
/// Without any frame for this long the socket is taken as lost.
const LIVENESS: Duration = Duration::from_secs(90);
/// The close that proves a reported exit.
const CLOSE_AFTER_EXIT: Duration = Duration::from_secs(10);
/// The end of the session after sending failed.
const WRITER_GRACE: Duration = Duration::from_secs(10);
/// The close reply, or the kill and close: nothing waits for them.
const FAREWELL: Duration = Duration::from_secs(2);

/// The read half as the library takes it. It can never write: every frame is written by
/// [`FrameWriter`].
struct ReadOnly<R>(R);

impl<R: AsyncRead + Unpin> AsyncRead for ReadOnly<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(context, buffer)
    }
}

impl<R: Unpin> AsyncWrite for ReadOnly<R> {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
    }
}

type Socket = WebSocket<ReadOnly<FrameGuard<ReadHalf<TokioIo<Upgraded>>>>>;
type Writer = FrameWriter<WriteHalf<TokioIo<Upgraded>>>;

/// The control frames the reader asks the writer for.
#[derive(Default)]
struct Slots {
    wanted: Mutex<Wanted>,
    changed: Notify,
}

#[derive(Default)]
struct Wanted {
    /// Only the latest ping is answered.
    pong: Option<Vec<u8>>,
    close: bool,
}

impl Slots {
    fn wanted(&self) -> MutexGuard<'_, Wanted> {
        self.wanted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pong(&self, payload: Vec<u8>) {
        self.wanted().pong = Some(payload);
        self.changed.notify_one();
    }

    fn close(&self) {
        self.wanted().close = true;
        self.changed.notify_one();
    }
}

/// A message being put together from its frames.
#[derive(Default)]
struct Messages {
    partial: Option<(OpCode, Vec<u8>)>,
}

/// The frames do not make a message.
struct Violation;

impl Messages {
    /// The message a data frame completes, if it does, of at most `limit` bytes.
    fn push(
        &mut self,
        opcode: OpCode,
        fin: bool,
        payload: &[u8],
        limit: usize,
    ) -> Result<Option<(OpCode, Vec<u8>)>, Violation> {
        let (opcode, mut data) = match (opcode, self.partial.take()) {
            (OpCode::Text | OpCode::Binary, None) => (opcode, Vec::new()),
            (OpCode::Continuation, Some(partial)) => partial,
            _ => return Err(Violation),
        };
        if payload.len() > limit.saturating_sub(data.len()) {
            return Err(Violation);
        }
        data.extend_from_slice(payload);
        if fin {
            return Ok(Some((opcode, data)));
        }
        self.partial = Some((opcode, data));
        Ok(None)
    }
}

/// How the reading side of a session ended.
#[derive(Clone, Copy)]
enum End {
    /// A well-formed close arrived, which is answered.
    Closed(ExecOutcome),
    /// The stream ended, broke the protocol or fell silent.
    Broken,
    Cancelled,
}

/// Reads `session_info` from an upgraded connection and starts the task that runs the exec.
///
/// The request has arrived by now, so every failure is an unknown outcome.
pub(super) async fn start(
    upgraded: Upgraded,
    deadline: Instant,
    probe: Probe,
) -> Result<ExecStream, CloudError> {
    let (read_half, write_half) = tokio::io::split(TokioIo::new(upgraded));
    let mut socket = WebSocket::after_handshake(ReadOnly(FrameGuard::new(read_half)), Role::Client);
    // The library writes nothing on its own, and rejects a frame of its maximum or more.
    socket.set_auto_close(false);
    socket.set_auto_pong(false);
    socket.set_max_message_size(MAX_SESSION_INFO + 1);
    let slots = Slots::default();
    if !matches!(
        timeout_at(deadline, session_info(&mut socket, &slots)).await,
        Ok(true)
    ) {
        return Err(CloudError::OutcomeUnknown { op: Op::Exec });
    }
    socket.set_max_message_size(MAX_FRAME + 1);

    let (stdin, input) = tokio::io::duplex(PIPE);
    let (output, stdout) = tokio::io::duplex(PIPE);
    let (decided, outcome) = watch::channel(None);
    let (cancel, cancelled) = oneshot::channel();
    probe.emit(ProbeEvent::Opened);
    let session = Session {
        socket,
        writer: FrameWriter::new(write_half),
        slots,
        probe,
    };
    tokio::spawn(session.run(input, output, cancelled, decided));
    Ok(ExecStream {
        stdin: Box::new(stdin),
        stdout: Box::new(stdout),
        control: Box::new(FlyExecControl {
            outcome,
            cancel: Some(cancel),
        }),
    })
}

/// Whether the first message is the `session_info` of a session without a terminal.
async fn session_info(socket: &mut Socket, slots: &Slots) -> bool {
    let mut messages = Messages::default();
    loop {
        let Ok(frame) = socket.read_frame().await else {
            return false;
        };
        match frame.opcode {
            OpCode::Ping => slots.pong(frame.payload.to_vec()),
            OpCode::Pong => {}
            OpCode::Close => return false,
            opcode => match messages.push(opcode, frame.fin, &frame.payload, MAX_SESSION_INFO) {
                Ok(Some((OpCode::Text, text))) => return is_session_info(&text),
                Ok(None) => {}
                Ok(Some(_)) | Err(Violation) => return false,
            },
        }
    }
}

fn is_session_info(text: &[u8]) -> bool {
    let Ok(info) = serde_json::from_slice::<Value>(text) else {
        return false;
    };
    let field = |name: &str| info.get(name);
    field("type").and_then(Value::as_str) == Some("session_info")
        && field("session_id")
            .and_then(Value::as_str)
            .is_some_and(|id| (1..=MAX_SESSION_ID).contains(&id.len()))
        && field("tty").and_then(Value::as_bool) == Some(false)
}

struct Session {
    socket: Socket,
    writer: Writer,
    slots: Slots,
    probe: Probe,
}

impl Session {
    async fn run(
        mut self,
        input: DuplexStream,
        output: DuplexStream,
        mut cancelled: oneshot::Receiver<()>,
        decided: watch::Sender<Option<ExecOutcome>>,
    ) {
        let end = {
            // Both are polled where they are and never recreated: neither a frame half read
            // nor one half written can be taken up again.
            let mut reading = pin!(read(&mut self.socket, output, &self.slots, &self.probe));
            let mut writing = pin!(write(&mut self.writer, input, &self.slots, &self.probe));
            let mut failed_at = None;
            let end = loop {
                tokio::select! {
                    biased;
                    _ = &mut cancelled => break End::Cancelled,
                    end = &mut reading => break end,
                    // It ends before the reader only when sending failed.
                    _ = &mut writing, if failed_at.is_none() => {
                        failed_at = Some(Instant::now());
                        self.probe.emit(ProbeEvent::WriterFailed);
                    }
                    () = sleep_until(failed_at.unwrap_or_else(Instant::now) + WRITER_GRACE),
                        if failed_at.is_some() => break End::Broken,
                }
            };
            let outcome = match end {
                End::Closed(outcome) => outcome,
                End::Broken => ExecOutcome::TransportEnded,
                End::Cancelled => ExecOutcome::Killed,
            };
            decided.send_replace(Some(outcome));
            self.probe.emit(ProbeEvent::Decided(outcome));
            if matches!(end, End::Closed(_)) && failed_at.is_none() {
                self.slots.close();
                let _ = timeout(FAREWELL, &mut writing).await;
            }
            end
        };
        // Nothing may follow an unfinished frame, so a kill that would is not sent.
        if matches!(end, End::Cancelled) && !self.writer.is_writing() {
            let _ = timeout(FAREWELL, async {
                self.writer.send(TEXT, &[KILL_SIGNAL]).await?;
                self.writer.send(CLOSE, &[&NORMAL_CLOSE]).await
            })
            .await;
        }
        self.probe.emit(ProbeEvent::TaskEnded);
    }
}

/// Passes stdout on and judges how the session ended.
async fn read(socket: &mut Socket, mut output: DuplexStream, slots: &Slots, probe: &Probe) -> End {
    let mut messages = Messages::default();
    let mut exit = None;
    let mut close_by = None;
    let mut written = 0_u64;
    let mut listened = true;
    let mut handled = 0_u32;
    loop {
        probe.emit(ProbeEvent::AwaitingSocket);
        let silent = Instant::now() + LIVENESS;
        let limit = close_by.map_or(silent, |close_by| silent.min(close_by));
        let Ok(Ok(frame)) = timeout_at(limit, socket.read_frame()).await else {
            return End::Broken;
        };
        match frame.opcode {
            OpCode::Ping => slots.pong(frame.payload.to_vec()),
            OpCode::Pong => {}
            OpCode::Close => {
                let exit = exit.filter(|_| messages.partial.is_none());
                return closed(&frame.payload, exit);
            }
            opcode => {
                let message = messages.push(opcode, frame.fin, &frame.payload, MAX_FRAME);
                let data = match message {
                    // Nothing but the close may follow the exit.
                    Ok(Some((OpCode::Binary, data))) if exit.is_none() => data,
                    Ok(None) => continue,
                    Ok(Some(_)) | Err(Violation) => return End::Broken,
                };
                match data.split_first() {
                    Some((&STDOUT, bytes)) => {
                        // A caller that dropped stdout still gets the outcome.
                        if listened {
                            listened = output.write_all(bytes).await.is_ok();
                            written += bytes.len() as u64;
                            probe.emit(ProbeEvent::StdoutWritten(written));
                        }
                    }
                    Some((&STDERR, _)) => {}
                    Some((&EXIT, &[code])) => {
                        exit = Some(code);
                        close_by = Some(Instant::now() + CLOSE_AFTER_EXIT);
                        probe.emit(ProbeEvent::ExitAccepted(code));
                        let _ = output.shutdown().await;
                    }
                    _ => return End::Broken,
                }
                // The task polls this before the writer. Steady output would otherwise
                // spend the whole cooperative budget before the writer gets its turn.
                handled = handled.wrapping_add(1);
                if handled.is_multiple_of(YIELD_EVERY) {
                    tokio::task::yield_now().await;
                }
            }
        }
    }
}

fn closed(payload: &[u8], exit: Option<u8>) -> End {
    let code = match payload {
        [] => None,
        [high, low, reason @ ..] if std::str::from_utf8(reason).is_ok() => {
            Some(u16::from_be_bytes([*high, *low]))
        }
        _ => return End::Broken,
    };
    End::Closed(match (exit, code) {
        (Some(exit), Some(NORMAL_CODE)) => ExecOutcome::Exited(exit),
        _ => ExecOutcome::TransportEnded,
    })
}

/// Sends stdin, pings and what the reader asks for. Returns after the close reply, or when
/// sending failed.
async fn write(
    writer: &mut Writer,
    mut input: DuplexStream,
    slots: &Slots,
    probe: &Probe,
) -> io::Result<()> {
    let mut ping = interval_at(Instant::now() + PING_EVERY, PING_EVERY);
    ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut chunk = vec![0; PIPE];
    let mut open = true;
    loop {
        let (pong, close) = {
            let mut wanted = slots.wanted();
            (wanted.pong.take(), wanted.close)
        };
        if let Some(pong) = pong {
            writer.send(PONG, &[&pong]).await?;
        }
        if close {
            return writer.send(CLOSE, &[&NORMAL_CLOSE]).await;
        }
        tokio::select! {
            biased;
            () = slots.changed.notified() => {}
            _ = ping.tick() => writer.send(PING, &[]).await?,
            read = input.read(&mut chunk), if open => match read {
                Ok(read) if read > 0 => writer.send(BINARY, &[&[STDIN], &chunk[..read]]).await?,
                _ => {
                    open = false;
                    writer.send(BINARY, &[&[STDIN_EOF]]).await?;
                    probe.emit(ProbeEvent::EofSent);
                }
            },
        }
    }
}
