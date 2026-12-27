//! A WebSocket server a test plays by hand. It runs nothing and sends raw bytes.
//!
//! The client's writes pass a gate the test controls, so that "the socket takes no more" is a
//! state the test makes and not one it has to wait for.

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use async_trait::async_trait;
use cloud::{
    CloudError, CloudProvider, EnvironmentId, ExecProbe, ExecSpec, ExecStream, FlyProvider,
    ProbeEvent, SessionKind, WsConnect, WsStream,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};
use tokio::sync::{mpsc, watch};

use super::{
    Request, TOKEN, credentials, exit, lock, provider, read_frame, read_request, session_info,
    switching,
};

/// What happens to the client's writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Writes {
    #[default]
    Pass,
    /// Not a byte is taken.
    Held,
    Fail,
}

pub struct Gate {
    state: Mutex<(Writes, Option<Waker>)>,
    refused: watch::Sender<usize>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            refused: watch::channel(0).0,
        }
    }
}

impl Gate {
    pub fn set(&self, writes: Writes) {
        let waker = {
            let mut state = lock(&self.state);
            state.0 = writes;
            state.1.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// How often a write was refused so far.
    pub fn refused(&self) -> usize {
        *self.refused.borrow()
    }

    /// Returns once a write has been refused.
    pub async fn until_refused(&self) {
        self.refused
            .subscribe()
            .wait_for(|count| *count > 0)
            .await
            .unwrap();
    }
}

struct Gated {
    io: DuplexStream,
    gate: Arc<Gate>,
}

impl AsyncRead for Gated {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(context, buffer)
    }
}

impl AsyncWrite for Gated {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        {
            let mut state = lock(&self.gate.state);
            match state.0 {
                Writes::Pass => {}
                Writes::Held => {
                    state.1 = Some(context.waker().clone());
                    self.gate.refused.send_modify(|count| *count += 1);
                    return Poll::Pending;
                }
                Writes::Fail => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            }
        }
        Pin::new(&mut self.io).poll_write(context, data)
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(context)
    }
}

/// One connection whose request has arrived and has not been answered.
pub struct Session {
    pub request: Request,
    pub io: DuplexStream,
    pub writes: Arc<Gate>,
}

impl Session {
    pub async fn send(&mut self, bytes: &[u8]) {
        // The client may have dropped the socket already.
        let _ = self.io.write_all(bytes).await;
    }

    /// Answers the upgrade and sends `session_info`.
    pub async fn open(&mut self) {
        let mut answer = switching(&self.request);
        answer.extend(session_info());
        self.send(&answer).await;
    }

    pub async fn frame(&mut self) -> Option<(u8, Vec<u8>)> {
        read_frame(&mut self.io).await
    }

    /// Every frame up to the end of the stream.
    pub async fn frames(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut frames = Vec::new();
        while let Some(frame) = self.frame().await {
            frames.push(frame);
        }
        frames
    }
}

pub struct Scripted {
    /// Whether the directory check of an exec is answered with exit 0 by itself.
    auto_check: bool,
    pub connects: AtomicUsize,
    sessions: mpsc::UnboundedSender<Session>,
}

/// A provider whose exec sessions a test plays. Its REST origin answers nothing.
pub struct Rig {
    pub provider: Arc<FlyProvider>,
    pub sessions: mpsc::UnboundedReceiver<Session>,
    pub probe: mpsc::UnboundedReceiver<ExecProbe>,
    pub connector: Arc<Scripted>,
    _store: tempfile::TempDir,
}

pub fn rig(auto_check: bool) -> Rig {
    let (connector, sessions) = scripted(auto_check);
    let (events, probe) = mpsc::unbounded_channel();
    let (credentials, store) = credentials(TOKEN);
    let provider = provider(
        credentials,
        "http://127.0.0.1:9",
        Arc::clone(&connector) as Arc<dyn WsConnect>,
        "/base".into(),
        Some(events),
    );
    Rig {
        provider: Arc::new(provider),
        sessions,
        probe,
        connector,
        _store: store,
    }
}

impl Rig {
    pub fn connects(&self) -> usize {
        self.connector.connects.load(Ordering::SeqCst)
    }

    /// Starts an exec on the sprite `box`, to be played by the caller.
    pub fn start(&self, spec: ExecSpec) -> tokio::task::JoinHandle<Result<ExecStream, CloudError>> {
        let provider = Arc::clone(&self.provider);
        tokio::spawn(async move { provider.exec(&EnvironmentId::new("box"), &spec).await })
    }

    /// An open exec of `true` and the server's end of its command session.
    pub async fn open(&mut self) -> (ExecStream, Session) {
        let exec = self.start(ExecSpec::new(["true"]).unwrap());
        let mut session = self.sessions.recv().await.unwrap();
        session.open().await;
        (exec.await.unwrap().unwrap(), session)
    }

    /// The next event of a `kind` session that `wanted` accepts.
    pub async fn until(
        &mut self,
        kind: SessionKind,
        wanted: impl Fn(ProbeEvent) -> bool,
    ) -> ProbeEvent {
        loop {
            let probe = self.probe.recv().await.unwrap();
            if probe.session == kind && wanted(probe.event) {
                return probe.event;
            }
        }
    }
}

fn scripted(auto_check: bool) -> (Arc<Scripted>, mpsc::UnboundedReceiver<Session>) {
    let (sessions, received) = mpsc::unbounded_channel();
    let scripted = Arc::new(Scripted {
        auto_check,
        connects: AtomicUsize::new(0),
        sessions,
    });
    (scripted, received)
}

#[async_trait]
impl WsConnect for Scripted {
    async fn connect(&self) -> io::Result<Box<dyn WsStream>> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        let (near, mut far) = tokio::io::duplex(64 * 1024);
        let writes = Arc::new(Gate::default());
        let gate = Arc::clone(&writes);
        let (auto_check, sessions) = (self.auto_check, self.sessions.clone());
        tokio::spawn(async move {
            let Some(request) = read_request(&mut far).await else {
                return;
            };
            let command = request.values("cmd");
            let check = matches!(command.first().map(String::as_str), Some("mkdir" | "test"));
            let mut session = Session {
                request,
                io: far,
                writes: gate,
            };
            if auto_check && check {
                session.open().await;
                session.send(&exit(0)).await;
                session.frames().await;
            } else {
                let _ = sessions.send(session);
            }
        });
        Ok(Box::new(Gated {
            io: near,
            gate: writes,
        }))
    }
}
