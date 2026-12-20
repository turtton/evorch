//! Reading frames of a video file through ffprobe and ffmpeg, in the run's own
//! sandbox, on one descriptor the file tool already approved.
//!
//! * A `VideoStore` (one per run) keeps the opened files, at most eight. A file
//!   is registered as a `std::fs::File`, never as a path; every ffprobe/ffmpeg
//!   gets a `try_clone` of it, rewound, as its stdin (`-i fd:`). No argument holds
//!   a path, and a path replaced after the approval is never read.
//! * A `VideoAccess` is what a run hands to the tools: the store plus the data URL
//!   budget this access may still return. Clones share the budget.
//! * Every operation runs in a task of its own. The task owns the run's
//!   serialization, the budget reservation and the child from before the launch
//!   until the child's exit is confirmed and the result has been handed over, so a
//!   caller that stops waiting never leaves a child, a reservation or a held lock
//!   behind, and the next operation cannot start earlier.

mod args;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fs::File;
use std::io::Seek;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use base64::Engine;
use sandbox::exec::{ProcessLaunch, ProcessSpec, VideoCommand, VideoProgram};
use sandbox::owned::{PipeChild, launch_cleanup_unconfirmed};
use sandbox::{Sandbox, SpawnLedger};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::oneshot;

use crate::result::{ToolImage, ToolResult, ToolVideo};
pub use args::VideoKind;
use args::{FrameSplitter, Plan, Probe, SplitError};

pub const MAX_STORE_ENTRIES: usize = 8;
pub const MAX_FRAMES_PER_CALL: u32 = 128;
pub const MAX_CALL_DATA_URL_BYTES: u64 = 64 << 20;
pub const BATCH_DATA_URL_BUDGET: u64 = 384 << 20;

const PROBE_STDOUT_LIMIT: usize = 64 * 1024;
const STDERR_LIMIT: usize = 16 * 1024;
const CHUNK: usize = 64 * 1024;
/// Safety valve against a decoder that neither exits nor fills its pipes. It is
/// not a success condition: normal completion is the child's exit and the end of
/// its output, and a process cannot signal "stuck", so a bound is the only guard.
const SAFETY_DEADLINE: Duration = Duration::from_secs(120);

#[cfg(windows)]
const TOOLS_MISSING: &str = r"Video reading requires the fd protocol. Install matching static ffmpeg.exe and ffprobe.exe 6.1 or newer in %ProgramFiles%\ffmpeg\bin.";
#[cfg(not(windows))]
const TOOLS_MISSING: &str = "Reading videos needs ffmpeg and ffprobe 6.1 or newer on the PATH inside the sandbox, and they were not found there. The sandbox sees PATH directories such as a per-user profile (/etc/profiles/per-user/<user>/bin), /usr/bin and Nix store paths, but not /run/current-system/sw/bin (the system profile) or anything under $HOME outside the workspace (for example ~/.nix-profile). Install them in a visible location.";
const STOPPED: &str =
    "Video processing stopped working in this run; start a new run to read videos.";
#[cfg(windows)]
const UNAVAILABLE: &str = r"The sandbox could not start video processing. Check that %ProgramFiles%\ffmpeg\bin contains both trusted standalone executables.";
#[cfg(not(windows))]
const UNAVAILABLE: &str =
    "Video processing is unavailable here: the sandbox could not start ffmpeg.";
const INTERNAL: &str = "Reading the video failed unexpectedly.";
const TOO_LARGE: &str = "Reading the video failed: the result would be too large; request a shorter interval, a lower fps or a smaller size.";

/// Bytes of a `data:` URL holding `base64_len` base64 characters of `media_type`.
#[must_use]
pub fn data_url_len(media_type: &str, base64_len: u64) -> u64 {
    (("data:".len() + media_type.len() + ";base64,".len()) as u64) + base64_len
}

/// Data URL bytes of a JPEG of `raw_bytes` bytes (padded base64).
#[must_use]
pub fn jpeg_data_url_len(raw_bytes: u64) -> u64 {
    data_url_len("image/jpeg", 4 * raw_bytes.div_ceil(3))
}

/// What a `read_frames` call asks for, as the model wrote it.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameRequest {
    pub start_seconds: f64,
    pub end_seconds: Option<f64>,
    pub fps: Option<f64>,
    pub size: Option<(u32, u32)>,
    pub crop_requested: bool,
    pub frames_requested: bool,
}

/// The order of what happened to a reservation and a child; read by tests only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum Event {
    Reserve(u64),
    Release(u64),
    Commit(u64),
    Seek,
    SpawnStart,
    ExitConfirmed,
    Send(bool),
    Poisoned,
    /// How a child ended (tests read it).
    Ended(Outcome),
    /// Bytes read from the child's stdout and stderr (tests read it).
    Read {
        stdout: u64,
        stderr: u64,
    },
}

#[derive(Clone, Default)]
struct Trace {
    #[cfg(test)]
    log: Arc<StdMutex<Vec<(u64, Event)>>>,
}

impl Trace {
    fn note(&self, operation: u64, event: Event) {
        #[cfg(test)]
        self.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((operation, event));
        #[cfg(not(test))]
        let _ = (operation, event);
    }
}

struct Budget {
    remaining: StdMutex<u64>,
    trace: Trace,
}

impl Budget {
    fn reserve(self: &Arc<Self>, operation: u64, amount: u64) -> Option<Reservation> {
        let mut remaining = self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *remaining < amount {
            return None;
        }
        *remaining -= amount;
        self.trace.note(operation, Event::Reserve(amount));
        Some(Reservation {
            budget: Arc::clone(self),
            amount,
            operation,
        })
    }

    fn give_back(&self, amount: u64) {
        *self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner) += amount;
    }
}

/// Data URL bytes set aside for one call. Dropping it returns all of them.
struct Reservation {
    budget: Arc<Budget>,
    amount: u64,
    operation: u64,
}

impl Reservation {
    /// Keeps `actual` bytes as spent and returns the rest.
    fn commit(mut self, actual: u64) {
        let actual = actual.min(self.amount);
        self.budget.give_back(self.amount - actual);
        self.budget
            .trace
            .note(self.operation, Event::Commit(actual));
        self.amount = 0;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.amount > 0 {
            self.budget.give_back(self.amount);
            self.budget
                .trace
                .note(self.operation, Event::Release(self.amount));
        }
    }
}

struct Entry {
    id: String,
    file: File,
    kind: VideoKind,
    probe: Probe,
}

struct Inner {
    entries: VecDeque<Entry>,
    next_seq: u64,
    poisoned: bool,
    /// Whether ffmpeg/ffprobe run here and the `fd` protocol exists; decided once.
    tools: Option<bool>,
}

#[cfg(test)]
#[derive(Default)]
struct Hooks {
    launch_fault: StdMutex<Option<std::io::Error>>,
    wait_fault: std::sync::atomic::AtomicBool,
    /// One-shot `(reached, proceed)` pair: the next launch stops before it starts.
    launch_gate: StdMutex<Option<Gate>>,
    /// Notified when the first output of a child has been read.
    read_started: Arc<tokio::sync::Notify>,
    /// Notified when an operation found the lock taken by another one.
    lock_pending: Arc<tokio::sync::Notify>,
    /// One-shot pair: the next operation stops after its child is confirmed gone,
    /// before its result is sent.
    before_send: StdMutex<Option<Gate>>,
}

#[cfg(test)]
type Gate = (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>);

/// The videos one run has opened. Create it from the run's own sandbox and ledger.
pub struct VideoStore {
    inner: Arc<tokio::sync::Mutex<Inner>>,
    sandbox: Arc<dyn Sandbox>,
    ledger: Option<SpawnLedger>,
    nonce: String,
    label: String,
    trace: Trace,
    operations: AtomicU64,
    #[cfg(test)]
    hooks: Hooks,
}

impl VideoStore {
    #[must_use]
    pub fn new(run_id: &str, sandbox: Arc<dyn Sandbox>, ledger: Option<SpawnLedger>) -> Arc<Self> {
        let nonce = uuid::Uuid::new_v4().simple().to_string()[..16].to_owned();
        Arc::new(Self {
            inner: Arc::new(tokio::sync::Mutex::new(Inner {
                entries: VecDeque::new(),
                next_seq: 1,
                poisoned: false,
                tools: None,
            })),
            sandbox,
            ledger,
            nonce,
            label: format!("video {run_id}"),
            trace: Trace::default(),
            operations: AtomicU64::new(0),
            #[cfg(test)]
            hooks: Hooks::default(),
        })
    }
}

/// What a run hands to the tools. Cloning shares the budget.
#[derive(Clone)]
pub struct VideoAccess {
    store: Arc<VideoStore>,
    budget: Arc<Budget>,
}

impl std::fmt::Debug for VideoAccess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VideoAccess")
            .field("remaining", &self.remaining())
            .finish_non_exhaustive()
    }
}

enum Op {
    Open {
        file: File,
        path: PathBuf,
        kind: VideoKind,
    },
    Metadata {
        id: String,
    },
    Frames {
        id: String,
        request: FrameRequest,
    },
}

impl VideoAccess {
    /// `remaining_data_url_bytes` is what this access may still return in total.
    #[must_use]
    pub fn new(store: Arc<VideoStore>, remaining_data_url_bytes: u64) -> Self {
        let budget = Arc::new(Budget {
            remaining: StdMutex::new(remaining_data_url_bytes),
            trace: store.trace.clone(),
        });
        Self { store, budget }
    }

    #[must_use]
    pub fn remaining(&self) -> u64 {
        *self
            .budget
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Probes and registers the file `read` opened. Only `read` calls this.
    pub(crate) async fn open(&self, file: File, path: &Path) -> ToolResult {
        let Some(kind) = VideoKind::from_path(path) else {
            return ToolResult::error(format!("{}: not a supported video file", file_name(path)));
        };
        self.dispatch(Op::Open {
            file,
            path: path.to_owned(),
            kind,
        })
        .await
    }

    /// The facts of an opened video. Dropping the future is safe: the operation's
    /// task finishes its own cleanup.
    pub async fn metadata(&self, video_id: &str) -> ToolResult {
        self.dispatch(Op::Metadata {
            id: video_id.to_owned(),
        })
        .await
    }

    /// Frames of an opened video as JPEG images, with their timestamps.
    pub async fn read_frames(&self, video_id: &str, request: &FrameRequest) -> ToolResult {
        self.dispatch(Op::Frames {
            id: video_id.to_owned(),
            request: request.clone(),
        })
        .await
    }

    async fn dispatch(&self, op: Op) -> ToolResult {
        let (sender, receiver) = oneshot::channel();
        let number = self.store.operations.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(run_operation(
            Arc::clone(&self.store),
            Arc::clone(&self.budget),
            number,
            op,
            sender,
        ));
        receiver
            .await
            .unwrap_or_else(|_| ToolResult::error(INTERNAL))
    }
}

/// What an operation produced, and what to do with the store and the reservation.
struct Finished {
    result: ToolResult,
    /// Data URL bytes actually returned; the reservation is kept at this size only
    /// if the result is delivered.
    spent: Option<u64>,
    /// The child's exit could not be confirmed: stop using this store.
    poison: bool,
}

impl Finished {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            result: ToolResult::error(message),
            spent: None,
            poison: false,
        }
    }

    fn succeeded(result: ToolResult) -> Self {
        Self {
            result,
            spent: None,
            poison: false,
        }
    }

    fn poisoned() -> Self {
        Self {
            result: ToolResult::error(STOPPED),
            spent: None,
            poison: true,
        }
    }
}

/// The exit of a child could not be confirmed.
struct Unconfirmed;

/// The state one operation's task carries through its steps.
struct Running<'a> {
    number: u64,
    budget: &'a Arc<Budget>,
    held: &'a mut Option<Reservation>,
    sender: &'a mut oneshot::Sender<ToolResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tools {
    Usable,
    /// ffprobe or its `fd` protocol is not there (decided once per store).
    Missing,
    /// Could not find out this time (not remembered).
    Unknown,
}

async fn acquire(
    store: &VideoStore,
    sender: &mut oneshot::Sender<ToolResult>,
) -> Option<tokio::sync::OwnedMutexGuard<Inner>> {
    let lock = Arc::clone(&store.inner).lock_owned();
    tokio::pin!(lock);
    #[cfg(test)]
    match std::future::poll_fn(|cx| std::task::Poll::Ready(lock.as_mut().poll(cx))).await {
        std::task::Poll::Ready(guard) => return Some(guard),
        std::task::Poll::Pending => store.hooks.lock_pending.notify_one(),
    }
    tokio::select! {
        guard = &mut lock => Some(guard),
        () = sender.closed() => None,
    }
}

async fn run_operation(
    store: Arc<VideoStore>,
    budget: Arc<Budget>,
    number: u64,
    op: Op,
    mut sender: oneshot::Sender<ToolResult>,
) {
    let Some(mut guard) = acquire(&store, &mut sender).await else {
        return;
    };
    if sender.is_closed() {
        return;
    }
    let mut held = None;
    let finished = store
        .execute(
            &mut guard,
            op,
            Running {
                number,
                budget: &budget,
                held: &mut held,
                sender: &mut sender,
            },
        )
        .await;
    if finished.poison {
        guard.poisoned = true;
        store.trace.note(number, Event::Poisoned);
        drop(held.take());
        let _ = sender.send(finished.result);
        return;
    }
    #[cfg(test)]
    {
        let barrier = store
            .hooks
            .before_send
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((reached, proceed)) = barrier {
            reached.notify_one();
            proceed.notified().await;
        }
    }
    let delivered = sender.send(finished.result).is_ok();
    store.trace.note(number, Event::Send(delivered));
    match (held.take(), finished.spent) {
        (Some(reservation), Some(spent)) if delivered => reservation.commit(spent),
        (reservation, _) => drop(reservation),
    }
    drop(guard);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The decoder exited by itself.
    Exited(bool),
    /// All the wanted frames arrived and the decoder was stopped.
    Complete,
    TooLarge,
    BadOutput,
    Cancelled,
    TimedOut,
    /// No process was started.
    NotStarted,
}

enum Sink {
    Text(Vec<u8>),
    Frames {
        splitter: FrameSplitter,
        wanted: u32,
    },
}

impl Sink {
    fn push(&mut self, chunk: &[u8]) -> Option<Outcome> {
        match self {
            Self::Text(buffer) => {
                buffer.extend_from_slice(chunk);
                (buffer.len() > PROBE_STDOUT_LIMIT).then_some(Outcome::BadOutput)
            }
            Self::Frames { splitter, wanted } => match splitter.push(chunk) {
                Ok(()) => (splitter.frame_count() >= *wanted as usize).then_some(Outcome::Complete),
                Err(SplitError::TooLarge | SplitError::FrameTooLarge) => Some(Outcome::TooLarge),
                Err(SplitError::NotJpeg) => Some(Outcome::BadOutput),
            },
        }
    }
}

struct Driven {
    outcome: Outcome,
    sink: Sink,
}

enum Stop {
    Eof,
    Early(Outcome),
}

async fn read_some<R: AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buffer: &mut [u8],
) -> std::io::Result<usize> {
    match pipe {
        Some(pipe) => pipe.read(buffer).await,
        None => std::future::pending().await,
    }
}

fn gone(id: &str) -> String {
    format!("video {id} is no longer open; read the file again")
}

impl VideoStore {
    async fn launch(
        &self,
        command: ProcessLaunch,
        run: &mut Running<'_>,
        deadline: tokio::time::Instant,
    ) -> std::io::Result<PipeChild> {
        #[cfg(test)]
        if let Some(error) = self
            .hooks
            .launch_fault
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            return Err(error);
        }
        let (stop, cancelled) = tokio::sync::watch::channel(false);
        let launch = command.spawn_until(self.ledger.clone(), &cancelled, deadline);
        #[cfg(test)]
        let launch = {
            let gate = self
                .hooks
                .launch_gate
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            match gate {
                // One poll starts the blocking launch; the gate then holds the task
                // with the launch already under way.
                Some((reached, proceed)) => {
                    let mut launch = Box::pin(launch);
                    let early =
                        std::future::poll_fn(|cx| std::task::Poll::Ready(launch.as_mut().poll(cx)))
                            .await;
                    reached.notify_one();
                    proceed.notified().await;
                    match early {
                        std::task::Poll::Ready(result) => return result,
                        std::task::Poll::Pending => launch,
                    }
                }
                None => Box::pin(launch),
            }
        };
        // Even if cancellation races launch, wait for the blocking owner.
        // A dropped launch must never release the store's serial lock early.
        tokio::pin!(launch);
        tokio::select! {
            biased;
            result = &mut launch => result,
            () = run.sender.closed() => {
                stop.send_replace(true);
                launch.await
            }
        }
    }

    /// Runs one command in the run's sandbox with `stdin` as its input and returns
    /// only after the child's exit is confirmed. Never falls back to the host.
    async fn drive(
        &self,
        run: &mut Running<'_>,
        command: VideoCommand,
        mut sink: Sink,
    ) -> Result<Driven, Unconfirmed> {
        let number = run.number;
        let not_started = |sink| {
            Ok(Driven {
                outcome: Outcome::NotStarted,
                sink,
            })
        };
        let command = match self.sandbox.prepare_process(ProcessSpec::Video {
            command,
            label: self.label.clone(),
        }) {
            Ok(command) => command,
            Err(error) => {
                tracing::debug!(%error, "video: the sandbox could not wrap the command");
                return not_started(sink);
            }
        };
        let deadline = tokio::time::Instant::now() + SAFETY_DEADLINE;
        self.trace.note(number, Event::SpawnStart);
        let mut child = match self.launch(command, run, deadline).await {
            Ok(child) => child,
            Err(error) if launch_cleanup_unconfirmed(&error) => {
                tracing::debug!(%error, "video: launch cleanup is unconfirmed");
                return Err(Unconfirmed);
            }
            Err(error) => {
                tracing::debug!(%error, "video: the command did not start");
                return not_started(sink);
            }
        };
        let mut stdout = child.take_stdout();
        let mut stderr = child.take_stderr();
        let mut out = vec![0_u8; CHUNK];
        let mut err = [0_u8; 4096];
        let (mut read_out, mut read_err) = (0_u64, 0_u64);
        let deadline = tokio::time::sleep_until(deadline);
        tokio::pin!(deadline);
        let stop = loop {
            if stdout.is_none() && stderr.is_none() {
                break Stop::Eof;
            }
            tokio::select! {
                biased;
                () = run.sender.closed() => break Stop::Early(Outcome::Cancelled),
                () = &mut deadline => break Stop::Early(Outcome::TimedOut),
                read = read_some(&mut stdout, &mut out) => match read {
                    Ok(0) => stdout = None,
                    Ok(count) => {
                        read_out += count as u64;
                        #[cfg(test)]
                        if matches!(sink, Sink::Frames { .. }) {
                            self.hooks.read_started.notify_one();
                        }
                        if let Some(outcome) = sink.push(&out[..count]) {
                            break Stop::Early(outcome);
                        }
                    }
                    Err(_) => break Stop::Early(Outcome::BadOutput),
                },
                read = read_some(&mut stderr, &mut err) => match read {
                    Ok(0) => stderr = None,
                    Ok(count) => {
                        read_err += count as u64;
                        if read_err > STDERR_LIMIT as u64 {
                            break Stop::Early(Outcome::BadOutput);
                        }
                    }
                    Err(_) => break Stop::Early(Outcome::BadOutput),
                },
            }
        };
        let (early, status) = match stop {
            Stop::Eof => tokio::select! {
                biased;
                status = child.wait() => (None, status),
                () = run.sender.closed() => (Some(Outcome::Cancelled), child.kill_and_wait().await),
                () = &mut deadline => (Some(Outcome::TimedOut), child.kill_and_wait().await),
            },
            Stop::Early(outcome) => (Some(outcome), child.kill_and_wait().await),
        };
        #[cfg(test)]
        let status = if self
            .hooks
            .wait_fault
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let _ = child.kill_and_wait().await;
            Err(std::io::Error::other("injected wait failure"))
        } else {
            status
        };
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                tracing::debug!(%error, "video: the child's exit could not be confirmed");
                return Err(Unconfirmed);
            }
        };
        self.trace.note(number, Event::ExitConfirmed);
        let outcome = early.unwrap_or(Outcome::Exited(status.success()));
        self.trace.note(number, Event::Ended(outcome));
        self.trace.note(
            number,
            Event::Read {
                stdout: read_out,
                stderr: read_err,
            },
        );
        if read_err > 0 {
            tracing::debug!(
                stderr_bytes = read_err,
                "video: command produced diagnostics"
            );
        }
        Ok(Driven { outcome, sink })
    }

    async fn execute(&self, inner: &mut Inner, op: Op, mut run: Running<'_>) -> Finished {
        if inner.poisoned {
            return Finished::failed(STOPPED);
        }
        match op {
            Op::Metadata { id } => match inner.entries.iter().find(|entry| entry.id == id) {
                Some(entry) => Finished::succeeded(ToolResult::success(
                    serde_json::json!({
                        "duration_seconds": entry.probe.duration,
                        "width": entry.probe.width,
                        "height": entry.probe.height,
                        "source_fps": entry.probe.source_fps,
                        "has_audio": false,
                    })
                    .to_string(),
                )),
                None => Finished::failed(gone(&id)),
            },
            Op::Open { file, path, kind } => {
                self.open_video(inner, &mut run, file, &path, kind).await
            }
            Op::Frames { id, request } => self.decode_frames(inner, &mut run, &id, &request).await,
        }
    }

    /// Decides once per store whether ffprobe and ffmpeg run here and have the `fd` protocol.
    async fn tools_usable(
        &self,
        inner: &mut Inner,
        run: &mut Running<'_>,
    ) -> Result<Tools, Unconfirmed> {
        match inner.tools {
            Some(true) => return Ok(Tools::Usable),
            Some(false) => return Ok(Tools::Missing),
            None => {}
        }
        // Both programs have to run inside the sandbox and know the `fd` protocol.
        let mut verdict = Some(true);
        for program in [VideoProgram::Ffprobe, VideoProgram::Ffmpeg] {
            let driven = self
                .drive(
                    run,
                    VideoCommand::Protocols(program),
                    Sink::Text(Vec::new()),
                )
                .await?;
            verdict = match (driven.outcome, driven.sink) {
                (Outcome::Exited(true), Sink::Text(listing)) => {
                    Some(args::lists_fd_protocol(&listing))
                }
                (Outcome::Exited(false), _) => Some(false),
                _ => None,
            };
            if verdict != Some(true) {
                break;
            }
        }
        inner.tools = verdict;
        Ok(match inner.tools {
            Some(true) => Tools::Usable,
            Some(false) => Tools::Missing,
            None => Tools::Unknown,
        })
    }

    async fn open_video(
        &self,
        inner: &mut Inner,
        run: &mut Running<'_>,
        file: File,
        path: &Path,
        kind: VideoKind,
    ) -> Finished {
        match self.tools_usable(inner, run).await {
            Ok(Tools::Usable) => {}
            Ok(Tools::Missing) => return Finished::failed(TOOLS_MISSING),
            Ok(Tools::Unknown) => return Finished::failed(UNAVAILABLE),
            Err(Unconfirmed) => return Finished::poisoned(),
        }
        let stdin = match rewound_clone(&file) {
            Ok(stdin) => stdin,
            Err(error) => {
                tracing::debug!(%error, "video: cannot duplicate the file descriptor");
                return Finished::failed(UNAVAILABLE);
            }
        };
        self.trace.note(run.number, Event::Seek);
        let driven = match self
            .drive(
                run,
                VideoCommand::Probe {
                    args: args::probe_args(kind),
                    input: stdin,
                },
                Sink::Text(Vec::new()),
            )
            .await
        {
            Ok(driven) => driven,
            Err(Unconfirmed) => return Finished::poisoned(),
        };
        let shown = path.display();
        let probe = match (driven.outcome, driven.sink) {
            (Outcome::Exited(true), Sink::Text(text)) => args::parse_probe(&text, kind),
            (Outcome::NotStarted, _) => return Finished::failed(UNAVAILABLE),
            (Outcome::Cancelled, _) => return Finished::failed("cancelled"),
            _ => Err("it could not be read as a video"),
        };
        let probe = match probe {
            Ok(probe) => probe,
            Err(reason) => {
                return Finished::failed(format!(
                    "{} is not a readable {} file: {reason}.",
                    file_name(path),
                    kind.media_type()
                ));
            }
        };
        let id = format!("v{}-{}", inner.next_seq, self.nonce);
        inner.next_seq += 1;
        if inner.entries.len() >= MAX_STORE_ENTRIES {
            inner.entries.pop_front();
        }
        let summary = format!(
            "Video {shown} ({}, {:.1} s, {}x{}). Audio is not provided.",
            kind.media_type(),
            probe.duration,
            probe.width,
            probe.height
        );
        inner.entries.push_back(Entry {
            id: id.clone(),
            file,
            kind,
            probe,
        });
        Finished::succeeded(ToolResult::success(summary).with_video(ToolVideo {
            video_id: id,
            media_type: kind.media_type().to_owned(),
            path: Some(path.to_owned()),
        }))
    }

    async fn decode_frames(
        &self,
        inner: &mut Inner,
        run: &mut Running<'_>,
        id: &str,
        request: &FrameRequest,
    ) -> Finished {
        let Some(entry) = inner.entries.iter().find(|entry| entry.id == id) else {
            return Finished::failed(gone(id));
        };
        let plan = match args::plan(request, &entry.probe) {
            Ok(plan) => plan,
            Err(message) => return Finished::failed(message),
        };
        let Some(reservation) = run.budget.reserve(run.number, plan.reserve()) else {
            return Finished::failed(TOO_LARGE);
        };
        let reserve = reservation.amount;
        *run.held = Some(reservation);
        let stdin = match rewound_clone(&entry.file) {
            Ok(stdin) => stdin,
            Err(error) => {
                tracing::debug!(%error, "video: cannot duplicate the file descriptor");
                return Finished::failed(UNAVAILABLE);
            }
        };
        self.trace.note(run.number, Event::Seek);
        let driven = match self
            .drive(
                run,
                VideoCommand::Decode {
                    args: args::decode_args(entry.kind, &plan),
                    input: stdin,
                },
                Sink::Frames {
                    splitter: FrameSplitter::new(reserve, plan.frames as usize),
                    wanted: plan.frames,
                },
            )
            .await
        {
            Ok(driven) => driven,
            Err(Unconfirmed) => return Finished::poisoned(),
        };
        frames_result(driven, &plan)
    }
}

fn rewound_clone(file: &File) -> std::io::Result<File> {
    let mut clone = file.try_clone()?;
    clone.rewind()?;
    Ok(clone)
}

fn frames_result(driven: Driven, plan: &Plan) -> Finished {
    let Sink::Frames { splitter, .. } = driven.sink else {
        return Finished::failed(INTERNAL);
    };
    let partial = splitter.has_partial_frame();
    match driven.outcome {
        Outcome::Complete => {}
        Outcome::Exited(true) if !partial => {}
        Outcome::TooLarge => return Finished::failed(TOO_LARGE),
        Outcome::TimedOut => return Finished::failed("Reading the video took too long."),
        Outcome::Cancelled => return Finished::failed("cancelled"),
        Outcome::NotStarted => return Finished::failed(UNAVAILABLE),
        _ => return Finished::failed("The video could not be decoded for that range."),
    }
    let frames = splitter.into_frames();
    if frames.is_empty() {
        return Finished::failed("No frames could be decoded for that range.");
    }
    let mut spent = 0;
    let mut stamps = Vec::new();
    let mut result = ToolResult::success(String::new());
    for (index, frame) in frames.iter().enumerate() {
        spent += jpeg_data_url_len(frame.len() as u64);
        let seconds = plan.start + index as f64 / plan.fps;
        stamps
            .push(serde_json::json!({ "timestamp_seconds": (seconds * 1000.0).round() / 1000.0 }));
        result = result.with_image(ToolImage {
            media_type: "image/jpeg".to_owned(),
            data: base64::engine::general_purpose::STANDARD.encode(frame),
            path: None,
        });
    }
    result.content = serde_json::json!({ "frames": stamps }).to_string();
    Finished {
        result,
        spent: Some(spent),
        poison: false,
    }
}

/// A path as shown in a failure: its last component only.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned())
}
