//! The executor process. Its control runtime only reads frames, answers queries, cancels
//! and keeps deadlines: it never runs a tool and never waits on a file or a pipe.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use sandbox::SpawnLedger;
use sandbox::owned::GuardRuntime;
use serde_json::Value;
use tokio::runtime::Builder;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tools::ToolExecutor;

use crate::call_thread::{
    self, CALL_THREAD, CANCELLED, CallEvent, CallJob, Decided, UNDECIDED, failed_result,
};
use crate::faults::Faults;
use crate::io::{Input, LOG_THREAD, Logger, Output, STDIN_THREAD, STDOUT_THREAD, start_input};
use crate::layout;
use crate::ledger::{Admit, CallKey, CallLock, Ledger};
use crate::protocol::{
    Activation, CancelCause, CoreFrame, ExecFrame, FatalReason, GateStatus, GuardInfo, MAX_ID_TEXT,
    MAX_LIST_CALL_IDS, MAX_REFUSAL_DETAIL, Outcome, PROTOCOL, RefusedReason, RejectReason, VERSION,
    Welcome, decode, is_call_id,
};

const CONTROL_THREAD: &str = "evorch-control-blocking";
const BUNDLE_ENV: &str = "EVORCH_PROCESS_GUARD_BUNDLE";
/// Ledger reads that run at once.
const FILE_OPERATIONS: usize = 4;
/// Frames waiting to be answered or sent at once; a core waits for at most 8 answers.
const MAX_PENDING_REQUESTS: usize = 64;
/// How long the last frames may take to reach a peer at exit.
const EXIT_FLUSH: Duration = Duration::from_secs(5);
const LAST_WORDS: Duration = Duration::from_secs(1);

/// The tools of the executor.
pub trait ToolFactory: Send + Sync + 'static {
    /// Applied before a call is admitted: refuses what an environment does not offer and
    /// returns the arguments to run with.
    ///
    /// # Errors
    /// Why the call is not run.
    fn prepare(&self, tool: &str, args: Value) -> Result<Value, RejectReason>;

    /// The executor of one call, working in `checkout` and registering every process it
    /// starts in `ledger`.
    fn build(&self, ledger: SpawnLedger, checkout: &Path) -> ToolExecutor;
}

/// The command line of the executor.
#[derive(Debug, Clone)]
pub struct ServerArgs {
    /// The environment's root, absolute.
    pub root: PathBuf,
    pub bid: String,
    pub activation: Activation,
}

/// Serves one connection on stdin and stdout, then returns the exit code.
#[must_use]
pub fn run(args: ServerArgs, factory: Arc<dyn ToolFactory>) -> u8 {
    let started = (|| {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .thread_name(CONTROL_THREAD)
            .build()?;
        let log = Logger::start(args.root.join(layout::EXECUTOR_LOG))?;
        let output = Output::start()?;
        let input = start_input()?;
        std::io::Result::Ok((runtime, log, output, input))
    })();
    let Ok((runtime, log, output, input)) = started else {
        return 1;
    };
    install_panic_hook(log.clone(), output.clone());
    let code = runtime.block_on(serve(args, factory, log.clone(), output, input));
    log.flush(LAST_WORDS);
    // Without waiting for the input thread or a blocking task.
    runtime.shutdown_background();
    code
}

/// A panic inside a call surfaces as that call's result; anywhere else it ends the
/// executor.
fn install_panic_hook(log: Logger, output: Output) {
    std::panic::set_hook(Box::new(move |info| {
        log.line(format!("panic: {info}"));
        let thread = thread::current();
        let name = thread.name().unwrap_or_default();
        let service = [
            "main",
            CONTROL_THREAD,
            STDIN_THREAD,
            STDOUT_THREAD,
            LOG_THREAD,
        ];
        debug_assert!(!service.contains(&CALL_THREAD));
        if service.contains(&name) {
            log.flush(LAST_WORDS);
            let fatal = ExecFrame::Fatal {
                reason: FatalReason::Panic,
            };
            output.send_last(&fatal, LAST_WORDS);
            std::process::abort();
        }
    }));
}

struct Refusal {
    reason: RefusedReason,
    detail: String,
}

fn refusal(reason: RefusedReason, detail: impl Into<String>) -> Refusal {
    let mut detail = detail.into();
    detail.truncate(detail.floor_char_boundary(MAX_REFUSAL_DETAIL));
    Refusal { reason, detail }
}

fn refused(refusal: Refusal) -> ExecFrame {
    ExecFrame::Refused {
        reason: refusal.reason,
        supported: [VERSION, VERSION],
        detail: refusal.detail,
    }
}

/// No component of the layout may be a symlink, whatever the working directory says.
fn check_layout(root: &Path, bid: &str) -> Result<(), Refusal> {
    let bundle = layout::bundle_dir(bid);
    let required = [
        layout::CHECKOUT_DIR,
        layout::STATE_DIR,
        layout::BIN_DIR,
        &bundle,
    ];
    let optional = [
        layout::LEDGER_DIR,
        layout::TMP_DIR,
        layout::OUTPUT_DIR,
        layout::LOG_DIR,
        layout::EXECUTOR_LOG,
    ];
    for (path, needed) in required
        .iter()
        .map(|path| (path, true))
        .chain(optional.iter().map(|path| (path, false)))
    {
        match fs::symlink_metadata(root.join(path)) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(refusal(RefusedReason::Layout, format!("symlink: {path}")));
            }
            Ok(meta) if needed && !meta.is_dir() => {
                return Err(refusal(
                    RefusedReason::Layout,
                    format!("not a directory: {path}"),
                ));
            }
            Ok(_) => {}
            Err(_) if !needed => {}
            Err(_) => {
                return Err(refusal(RefusedReason::Layout, format!("missing: {path}")));
            }
        }
    }
    Ok(())
}

/// Blocking: layout, the guard bundle of this environment, then the ledger and the fence.
fn initialise(args: &ServerArgs, instance: &str) -> Result<Welcome, Refusal> {
    check_layout(&args.root, &args.bid)?;
    let manifest = args
        .root
        .join(layout::bundle_dir(&args.bid))
        .join(layout::GUARD_MANIFEST_FILE);
    // The tools resolve the guard from the environment; it must be this bundle and no other.
    if std::env::var_os(BUNDLE_ENV).as_deref() != Some(manifest.as_os_str()) {
        return Err(refusal(
            RefusedReason::GuardUnavailable,
            "the guard bundle variable does not name this environment's bundle",
        ));
    }
    GuardRuntime::from_bundle(&manifest)
        .map_err(|error| refusal(RefusedReason::GuardUnavailable, error.to_string()))?;
    let ledger = Ledger::new(&args.root);
    let info = ledger
        .open(instance)
        .map_err(|error| refusal(RefusedReason::LedgerIo, error.to_string()))?;
    Ok(Welcome {
        v: VERSION,
        instance: instance.to_owned(),
        root: args.root.to_string_lossy().into_owned(),
        checkout: args
            .root
            .join(layout::CHECKOUT_DIR)
            .to_string_lossy()
            .into_owned(),
        bid: args.bid.clone(),
        ledger: info,
        gate: ledger.gate_summary(),
        activation: args.activation,
        guard: GuardInfo {
            manifest: manifest.to_string_lossy().into_owned(),
        },
    })
}

async fn serve(
    args: ServerArgs,
    factory: Arc<dyn ToolFactory>,
    log: Logger,
    output: Output,
    mut input: mpsc::Receiver<Input>,
) -> u8 {
    let faults = Faults::new(&args.root);
    let instance = uuid::Uuid::new_v4().to_string();
    log.line(format!("executor {instance} bundle {}", args.bid));

    // Without a hello the fence is left as it is, even while stdin stays open.
    let deadline = {
        let faults = faults.clone();
        tokio::task::spawn_blocking(move || faults.hello_deadline())
            .await
            .unwrap_or(crate::faults::HELLO_DEADLINE)
    };
    let first = tokio::time::timeout(deadline, input.recv()).await;
    let hello = match first {
        Ok(Some(Input::Line(line))) => decode::<CoreFrame>(&line).ok(),
        Ok(Some(Input::Violation)) => None,
        Ok(Some(Input::End) | None) | Err(_) => {
            log.line("no hello");
            return 0;
        }
    };
    let Some(CoreFrame::Hello { protocol, min, max }) = hello else {
        output
            .send(&ExecFrame::Fatal {
                reason: FatalReason::Protocol,
            })
            .await;
        output.flush(EXIT_FLUSH).await;
        return 1;
    };
    let welcome = if protocol != PROTOCOL || min > VERSION || max < VERSION {
        Err(refusal(RefusedReason::Version, "unsupported protocol"))
    } else {
        let (args, instance) = (args.clone(), instance.clone());
        tokio::task::spawn_blocking(move || initialise(&args, &instance))
            .await
            .unwrap_or_else(|_| Err(refusal(RefusedReason::LedgerIo, "initialisation failed")))
    };
    match welcome {
        Ok(welcome) => {
            // What blocks or degrades later calls is also left in the log.
            if welcome.ledger.damaged || welcome.gate.status != GateStatus::Ok {
                log.line(format!(
                    "ledger damaged: {}, gate: {:?}",
                    welcome.ledger.damaged, welcome.gate.status
                ));
            }
            output.send(&ExecFrame::Welcome(Box::new(welcome))).await;
        }
        Err(refusal) => {
            log.line(format!("refused {:?}: {}", refusal.reason, refusal.detail));
            output.send(&refused(refusal)).await;
            output.flush(EXIT_FLUSH).await;
            return 1;
        }
    }

    let (events, mut queued) = mpsc::unbounded_channel();
    let mut server = Server {
        ledger: Ledger::new(&args.root),
        checkout: args.root.join(layout::CHECKOUT_DIR),
        factory,
        instance,
        output: output.clone(),
        log,
        faults,
        events,
        tasks: JoinSet::new(),
        files: Arc::new(Semaphore::new(FILE_OPERATIONS)),
        pending: Arc::new(AtomicUsize::new(0)),
        results: VecDeque::new(),
        active: None,
        calls: 0,
        accepting: true,
    };
    while server.accepting || server.active.is_some() {
        server.flush_results();
        let deadline = server.next_deadline();
        tokio::select! {
            // Not reading is the bound on what a peer can make this executor queue.
            read = input.recv(), if server.accepting && server.has_room() => server.input(read).await,
            Some(event) = queued.recv() => server.event(event),
            () = sleep_until(deadline), if deadline.is_some() => server.expired(),
            () = output.broken(), if server.accepting => server.accepting = false,
            Some(_) = server.tasks.join_next(), if !server.tasks.is_empty() => {}
        }
    }
    server.flush_results();
    let finish = async { while server.tasks.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(EXIT_FLUSH, finish).await;
    output.flush(EXIT_FLUSH).await;
    0
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

enum Event {
    Admitted {
        call: u64,
        admit: Admit,
        key: CallKey,
        args: Value,
    },
    Call {
        call: u64,
        event: CallEvent,
    },
}

/// The one call this connection may be running.
struct Active {
    call: u64,
    id: String,
    winner: Arc<AtomicU8>,
    cancel: Option<oneshot::Sender<CancelCause>>,
    /// Taken by the call thread once admitted.
    listener: Option<oneshot::Receiver<CancelCause>>,
    cause: Option<CancelCause>,
    exec: Option<Instant>,
    notify: Option<Instant>,
    /// The notify deadline passed before the winner's event arrived.
    overdue: bool,
    proof: Option<Instant>,
    decided: Option<Decided>,
    sent: bool,
}

struct Server {
    ledger: Ledger,
    checkout: PathBuf,
    factory: Arc<dyn ToolFactory>,
    instance: String,
    output: Output,
    log: Logger,
    faults: Faults,
    events: mpsc::UnboundedSender<Event>,
    tasks: JoinSet<()>,
    files: Arc<Semaphore>,
    pending: Arc<AtomicUsize>,
    /// Result frames in the order they were decided.
    results: VecDeque<ExecFrame>,
    active: Option<Active>,
    calls: u64,
    accepting: bool,
}

impl Server {
    fn send(&mut self, frame: ExecFrame) {
        let (output, pending) = (self.output.clone(), Arc::clone(&self.pending));
        pending.fetch_add(1, Ordering::SeqCst);
        self.tasks.spawn(async move {
            output.send(&frame).await;
            pending.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn has_room(&self) -> bool {
        self.pending.load(Ordering::SeqCst) < MAX_PENDING_REQUESTS
    }

    fn result(&mut self, id: String, outcome: Outcome) {
        self.results.push_back(ExecFrame::Result { id, outcome });
    }

    fn flush_results(&mut self) {
        while let Some(frame) = self.results.pop_front() {
            self.send(frame);
        }
    }

    fn violation(&mut self) {
        self.log.line("protocol violation");
        self.send(ExecFrame::Fatal {
            reason: FatalReason::Protocol,
        });
        self.accepting = false;
    }

    async fn input(&mut self, read: Option<Input>) {
        let line = match read {
            Some(Input::Line(line)) => line,
            // A running call keeps its deadlines.
            Some(Input::End) | None => {
                self.accepting = false;
                return;
            }
            Some(Input::Violation) => return self.violation(),
        };
        match decode::<CoreFrame>(&line) {
            Ok(CoreFrame::Call {
                id,
                tool,
                args,
                run_id,
                call_id,
                parent_call_id,
            }) => {
                let key = CallKey {
                    id,
                    tool,
                    run_id,
                    call_id,
                    parent_call_id,
                };
                self.call(key, args);
            }
            Ok(CoreFrame::Query { req, id }) => self.query(req, id),
            Ok(CoreFrame::Cancel { req, id }) => {
                let found = self.active.as_ref().is_some_and(|call| call.id == id);
                if found {
                    self.cancel(CancelCause::Requested);
                }
                self.send(ExecFrame::CancelAck { req, id, found });
            }
            Ok(CoreFrame::List {
                req,
                run_id,
                call_ids,
            }) if call_ids.len() <= MAX_LIST_CALL_IDS && run_id.len() <= MAX_ID_TEXT => {
                self.list(req, run_id, call_ids);
            }
            Ok(CoreFrame::List { .. } | CoreFrame::Hello { .. }) | Err(_) => self.violation(),
        }
    }

    /// Runs a ledger read away from the control runtime and sends its answer.
    fn answer(&mut self, work: impl FnOnce(&Ledger) -> ExecFrame + Send + 'static) {
        self.pending.fetch_add(1, Ordering::SeqCst);
        let (ledger, output) = (self.ledger.clone(), self.output.clone());
        let (files, pending) = (Arc::clone(&self.files), Arc::clone(&self.pending));
        self.tasks.spawn(async move {
            let permit = files.acquire_owned().await;
            let read = tokio::task::spawn_blocking(move || work(&ledger)).await;
            // A peer that stopped reading must not keep admissions waiting.
            drop(permit);
            if let Ok(frame) = read {
                output.send(&frame).await;
            }
            pending.fetch_sub(1, Ordering::SeqCst);
        });
    }

    fn query(&mut self, req: u64, id: String) {
        self.faults.query();
        self.answer(move |ledger| ExecFrame::State {
            req,
            state: ledger.state(&id),
            id,
        });
    }

    fn list(&mut self, req: u64, run_id: String, call_ids: Vec<String>) {
        self.answer(move |ledger| {
            ExecFrame::Listed(Box::new(ledger.list(req, &run_id, &call_ids)))
        });
    }

    fn call(&mut self, key: CallKey, args: Value) {
        if self.active.is_some() {
            return self.result(key.id, Outcome::Busy);
        }
        self.calls += 1;
        let call = self.calls;
        let (cancel, listener) = oneshot::channel();
        self.active = Some(Active {
            call,
            id: key.id.clone(),
            winner: Arc::new(AtomicU8::new(UNDECIDED)),
            cancel: Some(cancel),
            listener: Some(listener),
            cause: None,
            exec: None,
            notify: None,
            overdue: false,
            proof: None,
            decided: None,
            sent: false,
        });
        let (ledger, factory) = (self.ledger.clone(), Arc::clone(&self.factory));
        let (instance, events) = (self.instance.clone(), self.events.clone());
        let files = Arc::clone(&self.files);
        self.tasks.spawn(async move {
            let _permit = files.acquire_owned().await;
            let admitted = tokio::task::spawn_blocking(move || {
                let reject = |reason| Admit::Refused(Outcome::Rejected { reason });
                if !is_call_id(&key.id) {
                    return (reject(RejectReason::InvalidId), key, Value::Null);
                }
                match factory.prepare(&key.tool, args) {
                    Ok(args) => (ledger.admit(&key, &instance), key, args),
                    Err(reason) => (reject(reason), key, Value::Null),
                }
            })
            .await;
            if let Ok((admit, key, args)) = admitted {
                let _ = events.send(Event::Admitted {
                    call,
                    admit,
                    key,
                    args,
                });
            }
        });
    }

    /// Asks the call to stop and starts the deadlines of the decision: the call may no
    /// longer be able to report one.
    fn cancel(&mut self, cause: CancelCause) {
        let (notify, proof) = (self.faults.notify_deadline(), self.faults.proof_deadline());
        let Some(call) = &mut self.active else {
            return;
        };
        if call.decided.is_some() {
            return;
        }
        let Some(cancel) = call.cancel.take() else {
            return;
        };
        let _ = cancel.send(cause);
        call.cause = Some(cause);
        call.exec = None;
        arm(call, notify, proof);
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::Admitted {
                call,
                admit,
                key,
                args,
            } => self.admitted(call, admit, key, args),
            Event::Call { call, event } => self.reported(call, event),
        }
    }

    fn admitted(&mut self, number: u64, admit: Admit, key: CallKey, args: Value) {
        let limit = self.faults.exec_limit();
        let Some(call) = &mut self.active else {
            return;
        };
        if call.call != number {
            return;
        }
        let lock: CallLock = match admit {
            Admit::Admitted(lock) => lock,
            Admit::Refused(outcome) => {
                // A cancel may have been answered while the admission was still waiting.
                let answered = call.sent;
                // The id of a rejected call may be anything a frame can hold.
                let id: String = key.id.chars().take(64).collect();
                self.log.line(format!("call {id:?} not run: {outcome:?}"));
                self.active = None;
                if !answered {
                    self.result(key.id, outcome);
                }
                return;
            }
        };
        if call.cause.is_none() {
            call.exec = Instant::now().checked_add(limit);
        }
        let Some(cancel) = call.listener.take() else {
            return;
        };
        let events = self.events.clone();
        let job = CallJob {
            key,
            args,
            lock,
            ledger: self.ledger.clone(),
            factory: Arc::clone(&self.factory),
            checkout: self.checkout.clone(),
            winner: Arc::clone(&call.winner),
            cancel,
            report: Box::new(move |event| {
                let _ = events.send(Event::Call {
                    call: number,
                    event,
                });
            }),
            faults: self.faults.clone(),
            log: self.log.clone(),
        };
        if let Err(error) = call_thread::spawn(job) {
            self.log.line(format!("call thread unavailable: {error}"));
            self.reported(number, CallEvent::Proof(false));
        }
    }

    fn reported(&mut self, number: u64, event: CallEvent) {
        let (notify, proof) = (self.faults.notify_deadline(), self.faults.proof_deadline());
        let Some(call) = &mut self.active else {
            return;
        };
        if call.call != number {
            return;
        }
        match event {
            CallEvent::Decided(decided) => {
                call.exec = None;
                arm(call, notify, proof);
                call.decided = Some(decided);
                if call.overdue {
                    self.send_outcome(false);
                }
            }
            CallEvent::Proof(proven) => {
                self.send_outcome(proven);
                self.active = None;
            }
        }
    }

    /// Sends the one result frame of the admitted call, if it has not gone out.
    fn send_outcome(&mut self, stopped: bool) {
        let Some(call) = &mut self.active else {
            return;
        };
        if call.sent {
            return;
        }
        let outcome = match call.decided.clone() {
            Some(Decided::Done(result)) => Outcome::Completed { result, stopped },
            Some(Decided::Cancelled(cause)) => Outcome::Cancelled { stopped, cause },
            None => {
                let claimed = call.winner.compare_exchange(
                    UNDECIDED,
                    CANCELLED,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                match (claimed, call.cause) {
                    (Ok(_) | Err(CANCELLED), Some(cause)) => Outcome::Cancelled {
                        stopped: false,
                        cause,
                    },
                    // The call thread failed before it could report.
                    _ => Outcome::Completed {
                        result: failed_result(),
                        stopped: false,
                    },
                }
            }
        };
        call.sent = true;
        call.notify = None;
        let id = call.id.clone();
        self.result(id, outcome);
    }

    fn next_deadline(&self) -> Option<Instant> {
        let call = self.active.as_ref()?;
        [call.exec, call.notify, call.proof]
            .into_iter()
            .flatten()
            .min()
    }

    fn expired(&mut self) {
        let now = Instant::now();
        let due = |deadline: Option<Instant>| deadline.is_some_and(|deadline| deadline <= now);
        let Some(call) = &mut self.active else {
            return;
        };
        if due(call.proof) {
            // No `.stop` is written: the gate keeps this call.
            self.log
                .line(format!("call {} not proven stopped; aborting", call.id));
            self.log.flush(LAST_WORDS);
            std::process::abort();
        }
        if due(call.notify) {
            call.notify = None;
            // A tool that won but has not recorded its result yet reports soon.
            if call.decided.is_none() && call.winner.load(Ordering::SeqCst) == call_thread::DONE {
                call.overdue = true;
            } else {
                self.send_outcome(false);
            }
            return;
        }
        if due(call.exec) {
            call.exec = None;
            self.cancel(CancelCause::ExecLimit);
        }
    }
}

/// Starts the two deadlines of a decision, unless an earlier one already did.
fn arm(call: &mut Active, notify: Duration, proof: Duration) {
    if call.proof.is_none() {
        let now = Instant::now();
        call.proof = now.checked_add(proof);
        if !call.sent {
            call.notify = now.checked_add(notify);
        }
    }
}
