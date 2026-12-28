//! One welcomed executor, split into a writer task, a reader task and the control of the
//! exec.
//!
//! Every frame goes out through the writer, so a caller that goes away never leaves a
//! partial line behind. A route is registered and its frame queued without an await in
//! between, and is resolved once: by the answer, or by the death of the session.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use cloud::{EnvironmentId, ExecControl};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::connect::{Connection, Frames, Stdin};
use crate::protocol::{
    CoreFrame, ExecFrame, Listed, MAX_ID_TEXT, MAX_LIST_BYTES, MAX_LIST_CALL_IDS, MAX_LIST_ENTRIES,
    Outcome, State, Welcome, decode, encode, is_call_id, to_bounded_json,
};

use super::outcome::{DeathCause, state_within_bounds, within_bounds};
use super::pool::{ControlError, SessionPool};
use super::{ProbeEvent, lock};

/// A safety net for a peer that stopped reading; a frame is never given up half written
/// while the session lives.
const WRITE_TIMEOUT: Duration = Duration::from_secs(60);
/// A safety net for a query, cancel or list that is never answered. The executor answers
/// them while a tool runs.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// Queries, cancels and lists awaited at once (the protocol's bound for a core).
const REQUESTS: usize = 8;
/// A longer line is decoded on a blocking thread.
const INLINE_DECODE: usize = 1024 * 1024;

pub(super) enum CallReply {
    Result(Outcome),
    /// The result was over a bound.
    Invalid,
    Dead(DeathCause),
}

enum ReqReply {
    State(State),
    CancelAck,
    Listed(Box<Listed>),
    Dead(DeathCause),
}

enum ReqKind {
    Query { id: String, parent: bool },
    Cancel { id: String },
    List,
}

struct CallRoute {
    tx: oneshot::Sender<CallReply>,
    parent: bool,
}

struct ReqRoute {
    kind: ReqKind,
    tx: oneshot::Sender<ReqReply>,
    _permit: OwnedSemaphorePermit,
    deadline: Instant,
}

#[derive(Default)]
struct Routes {
    dead: Option<DeathCause>,
    calls: HashMap<String, CallRoute>,
    reqs: HashMap<u64, ReqRoute>,
    /// The session's own deadlines: they outlive whoever asked.
    deadlines: BTreeSet<(Instant, u64)>,
}

impl Routes {
    /// The route of request `req`, if it is of the kind `fits`.
    fn take_req(&mut self, req: u64, fits: impl Fn(&ReqKind) -> bool) -> Option<ReqRoute> {
        if !self.reqs.get(&req).is_some_and(|route| fits(&route.kind)) {
            return None;
        }
        let route = self.reqs.remove(&req)?;
        self.deadlines.remove(&(route.deadline, req));
        Some(route)
    }
}

#[derive(Default)]
struct Io {
    reader: Option<AbortHandle>,
    writer: Option<AbortHandle>,
    control: Option<Box<dyn ExecControl>>,
}

/// Where a session reports its death.
pub(super) struct Home {
    pub pool: Weak<SessionPool>,
    pub env: EnvironmentId,
    pub epoch: u64,
}

pub(super) struct Session {
    pub id: u64,
    home: Home,
    pub welcome: Welcome,
    out: mpsc::UnboundedSender<Vec<u8>>,
    routes: Mutex<Routes>,
    dead: AtomicBool,
    next_req: AtomicU64,
    reqs: Arc<Semaphore>,
    /// A request deadline was added.
    armed: Notify,
    io: Mutex<Io>,
}

impl Session {
    /// Must be called inside a runtime.
    pub(super) fn start(id: u64, home: Home, connection: Connection) -> Arc<Self> {
        let welcome = connection.welcome().clone();
        let (stdin, frames, control) = connection.into_parts();
        let (out, lines) = mpsc::unbounded_channel();
        let session = Arc::new(Self {
            id,
            home,
            welcome,
            out,
            routes: Mutex::default(),
            dead: AtomicBool::new(false),
            next_req: AtomicU64::new(1),
            reqs: Arc::new(Semaphore::new(REQUESTS)),
            armed: Notify::new(),
            io: Mutex::default(),
        });
        // Held so that a task that dies at once finds the other's handle.
        let mut io = lock(&session.io);
        io.control = Some(control);
        let writer = tokio::spawn(write(Arc::clone(&session), stdin, lines));
        io.writer = Some(writer.abort_handle());
        let reader = tokio::spawn(read(Arc::clone(&session), frames));
        io.reader = Some(reader.abort_handle());
        drop(io);
        session
    }

    pub(super) fn is_dead(&self) -> bool {
        self.dead.load(Ordering::SeqCst)
    }

    fn cause(&self) -> DeathCause {
        lock(&self.routes).dead.unwrap_or(DeathCause::Closed)
    }

    /// Registers the route of a call and queues its frame. Does not wait: the pool calls
    /// this under its lock.
    pub(super) fn register_call(
        &self,
        record_id: &str,
        parent: bool,
        line: Vec<u8>,
    ) -> Result<oneshot::Receiver<CallReply>, DeathCause> {
        let mut routes = lock(&self.routes);
        if let Some(cause) = routes.dead {
            return Err(cause);
        }
        let (tx, rx) = oneshot::channel();
        routes
            .calls
            .insert(record_id.to_owned(), CallRoute { tx, parent });
        // The writer is gone only once the session is dead.
        let _ = self.out.send(line);
        Ok(rx)
    }

    /// Ends the session if the result of `record_id` is still awaited here.
    pub(super) fn expire_call(&self, record_id: &str) {
        self.die_when(DeathCause::CallExpired, false, |routes| {
            routes.calls.contains_key(record_id)
        });
    }

    pub(super) fn die(&self, cause: DeathCause) {
        self.die_when(cause, false, |_| true);
    }

    /// Ends the session and its exec, for the pool's close.
    pub(super) fn kill(&self) {
        self.die_when(DeathCause::Closed, true, |_| true);
    }

    /// Marks the session dead, detaches it from its slot and only then tells whoever
    /// waits, so that nobody who hears of the death is handed this session again.
    fn die_when(&self, cause: DeathCause, kill: bool, when: impl FnOnce(&Routes) -> bool) {
        let (calls, reqs) = {
            let mut routes = lock(&self.routes);
            if routes.dead.is_some() || !when(&routes) {
                return;
            }
            routes.dead = Some(cause);
            self.dead.store(true, Ordering::SeqCst);
            routes.deadlines.clear();
            (
                std::mem::take(&mut routes.calls),
                std::mem::take(&mut routes.reqs),
            )
        };
        self.reqs.close();
        let Io {
            reader,
            writer,
            control,
        } = std::mem::take(&mut *lock(&self.io));
        // The task that called this stops at its next await; nothing below waits.
        for task in [reader, writer].into_iter().flatten() {
            task.abort();
        }
        if let Some(mut control) = control
            && kill
        {
            let _ = control.kill();
        }
        let deliver = move || {
            for route in calls.into_values() {
                let _ = route.tx.send(CallReply::Dead(cause));
            }
            for route in reqs.into_values() {
                let _ = route.tx.send(ReqReply::Dead(cause));
            }
        };
        match self.home.pool.upgrade() {
            Some(pool) => {
                pool.session_ended(&self.home.env, self.home.epoch, self.id);
                pool.hooks
                    .defer(&pool.runtime, ProbeEvent::DieBeforeNotify, deliver);
            }
            None => deliver(),
        }
    }

    async fn request(
        &self,
        kind: ReqKind,
        frame: impl FnOnce(u64) -> CoreFrame,
    ) -> Result<ReqReply, ControlError> {
        let permit = Arc::clone(&self.reqs)
            .acquire_owned()
            .await
            .map_err(|_| ControlError::Transport(self.cause()))?;
        let req = self.next_req.fetch_add(1, Ordering::Relaxed);
        let line = encode(&frame(req)).map_err(|_| ControlError::InvalidRequest)?;
        let (tx, rx) = oneshot::channel();
        {
            let mut routes = lock(&self.routes);
            if let Some(cause) = routes.dead {
                return Err(ControlError::Transport(cause));
            }
            let deadline = Instant::now() + REQUEST_TIMEOUT;
            routes.reqs.insert(
                req,
                ReqRoute {
                    kind,
                    tx,
                    _permit: permit,
                    deadline,
                },
            );
            routes.deadlines.insert((deadline, req));
            let _ = self.out.send(line);
        }
        self.armed.notify_one();
        match rx.await {
            Ok(ReqReply::Dead(cause)) => Err(ControlError::Transport(cause)),
            Ok(reply) => Ok(reply),
            Err(_) => Err(ControlError::Transport(self.cause())),
        }
    }

    /// `parent` says whether the call asked about has a parent call.
    pub(super) async fn query(&self, id: &str, parent: bool) -> Result<State, ControlError> {
        let kind = ReqKind::Query {
            id: id.to_owned(),
            parent,
        };
        let frame = |req| CoreFrame::Query {
            req,
            id: id.to_owned(),
        };
        match self.request(kind, frame).await? {
            ReqReply::State(state) => Ok(state),
            _ => Err(ControlError::Transport(DeathCause::Violation)),
        }
    }

    pub(super) async fn cancel(&self, id: &str) -> Result<(), ControlError> {
        let kind = ReqKind::Cancel { id: id.to_owned() };
        let frame = |req| CoreFrame::Cancel {
            req,
            id: id.to_owned(),
        };
        self.request(kind, frame).await.map(|_| ())
    }

    pub(super) async fn list(
        &self,
        run_id: &str,
        call_ids: &[String],
    ) -> Result<Listed, ControlError> {
        // The executor takes a request over these bounds as a broken connection.
        if run_id.len() > MAX_ID_TEXT
            || call_ids.len() > MAX_LIST_CALL_IDS
            || call_ids.iter().any(|call| call.len() > MAX_ID_TEXT)
        {
            return Err(ControlError::InvalidRequest);
        }
        let frame = |req| CoreFrame::List {
            req,
            run_id: run_id.to_owned(),
            call_ids: call_ids.to_vec(),
        };
        match self.request(ReqKind::List, frame).await? {
            ReqReply::Listed(listed) => Ok(*listed),
            _ => Err(ControlError::Transport(DeathCause::Violation)),
        }
    }

    /// Handles one line. `false` ends the reader.
    async fn receive(&self, line: Vec<u8>) -> bool {
        let frame = if line.len() > INLINE_DECODE {
            tokio::task::spawn_blocking(move || decode::<ExecFrame>(&line).ok())
                .await
                .ok()
                .flatten()
        } else {
            decode::<ExecFrame>(&line).ok()
        };
        match frame {
            None => self.die(DeathCause::Frame),
            Some(ExecFrame::Result { id, outcome }) => return self.result(&id, outcome),
            Some(ExecFrame::State { req, id, state }) => {
                let route = lock(&self.routes).take_req(
                    req,
                    |kind| matches!(kind, ReqKind::Query { id: asked, .. } if *asked == id),
                );
                if let Some(route) = route {
                    let parent = matches!(route.kind, ReqKind::Query { parent: true, .. });
                    if state_within_bounds(&state, parent) {
                        let _ = route.tx.send(ReqReply::State(state));
                        return true;
                    }
                    self.die(DeathCause::Violation);
                    let _ = route.tx.send(ReqReply::Dead(DeathCause::Violation));
                } else {
                    self.die(DeathCause::Violation);
                }
            }
            Some(ExecFrame::CancelAck { req, id, .. }) => {
                let route = lock(&self.routes).take_req(
                    req,
                    |kind| matches!(kind, ReqKind::Cancel { id: asked } if *asked == id),
                );
                if let Some(route) = route {
                    let _ = route.tx.send(ReqReply::CancelAck);
                    return true;
                }
                self.die(DeathCause::Violation);
            }
            Some(ExecFrame::Listed(listed)) => {
                let route =
                    lock(&self.routes).take_req(listed.req, |kind| matches!(kind, ReqKind::List));
                if let Some(route) = route {
                    if listed_within_bounds(&listed) {
                        let _ = route.tx.send(ReqReply::Listed(listed));
                        return true;
                    }
                    self.die(DeathCause::Violation);
                    let _ = route.tx.send(ReqReply::Dead(DeathCause::Violation));
                } else {
                    self.die(DeathCause::Violation);
                }
            }
            Some(ExecFrame::Fatal { .. }) => self.die(DeathCause::Fatal),
            Some(
                ExecFrame::Welcome(_) | ExecFrame::Refused { .. } | ExecFrame::LaunchFailed { .. },
            ) => self.die(DeathCause::Violation),
        }
        false
    }

    fn result(&self, id: &str, outcome: Outcome) -> bool {
        let Some(route) = lock(&self.routes).calls.remove(id) else {
            self.die(DeathCause::Violation);
            return false;
        };
        // The session ends before the reply goes out: the next operation must not get it.
        let (reply, end) = match outcome {
            Outcome::Completed { ref result, .. } if !within_bounds(result, route.parent) => {
                (CallReply::Invalid, Some(DeathCause::Violation))
            }
            Outcome::Superseded => (CallReply::Result(outcome), Some(DeathCause::Superseded)),
            _ => (CallReply::Result(outcome), None),
        };
        if let Some(cause) = end {
            self.die(cause);
        }
        let _ = route.tx.send(reply);
        end.is_none()
    }
}

/// The bounds the ledger keeps when it lists (A1), checked before anything is passed on.
fn listed_within_bounds(listed: &Listed) -> bool {
    if listed.entries.len() > MAX_LIST_ENTRIES {
        return false;
    }
    let mut bytes = 0;
    listed.entries.iter().all(|entry| {
        if !is_call_id(&entry.id)
            || entry.call_id.len() > MAX_ID_TEXT
            || entry
                .parent_call_id
                .as_ref()
                .is_some_and(|parent| parent.len() > MAX_ID_TEXT)
        {
            return false;
        }
        let Ok(json) = to_bounded_json(entry, MAX_LIST_BYTES) else {
            return false;
        };
        bytes += json.len() + 1;
        bytes <= MAX_LIST_BYTES
    })
}

async fn read(session: Arc<Session>, mut frames: Frames) {
    loop {
        let due = lock(&session.routes)
            .deadlines
            .first()
            .map(|(deadline, _)| *deadline);
        tokio::select! {
            line = frames.line() => match line {
                Ok(Some(line)) => {
                    if !session.receive(line).await {
                        return;
                    }
                }
                Ok(None) => return session.die(DeathCause::Eof),
                Err(_) => return session.die(DeathCause::Frame),
            },
            () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                return session.die(DeathCause::RequestTimeout);
            }
            () = session.armed.notified() => {}
        }
    }
}

async fn write(
    session: Arc<Session>,
    mut stdin: Stdin,
    mut lines: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    while let Some(line) = lines.recv().await {
        let written = tokio::time::timeout(WRITE_TIMEOUT, async {
            stdin.write_all(&line).await?;
            stdin.flush().await
        })
        .await;
        if !matches!(written, Ok(Ok(()))) {
            return session.die(DeathCause::WriteFailed);
        }
    }
}
