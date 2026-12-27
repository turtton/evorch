//! The signal inbox and its observers on macOS (ADR 0054 D1, item 4), replacing `signalfd`.
//!
//! - [`block_at_entry`] blocks the shutdown signals before the first thread exists, so every
//!   thread inherits the mask (Darwin cannot read another thread's mask; gap 2 of the ADR).
//! - [`SignalReader`] is one thread blocked in `sigwait`. It takes each `SIGINT`/`SIGTERM`
//!   (also one pending on another thread, or pending since before the reader existed) and
//!   forwards it to a pipe; the lifecycle counts what it reads as **consumed**.
//! - [`SignalObserver`] is a kqueue with `EVFILT_SIGNAL`, registered while the process is still
//!   single-threaded, plus a `sigpending` seed at that moment (the filter does not report a
//!   signal already pending at registration). It counts delivery attempts and never consumes.
//!   Darwin's `EVFILT_SIGNAL` behaves as `EV_CLEAR`, so each observer (watchdog, final check)
//!   has its own registration and keeps its own running total.
//!
//! The final check refuses the exec when an observer's delivered total is above the consumed
//! count ([`SignalObserver::unconsumed`]). Two deliveries the kernel merged into one pending
//! signal make this err towards refusing, never towards losing a shutdown request.
use super::{cvt, cvt_code};
use std::{
    fs::File,
    io::{self, Read},
    mem,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
        unix::thread::JoinHandleExt,
    },
    ptr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
};

/// The shutdown signals the inbox serves.
pub const SHUTDOWN_SIGNALS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGTERM];
/// The private signal that the owner sends to the reader thread only (`pthread_kill`) to stop it.
pub const STOP_SIGNAL: libc::c_int = libc::SIGUSR2;

fn signal_set(signals: &[libc::c_int]) -> libc::sigset_t {
    // SAFETY: sigemptyset/sigaddset only write the local set.
    let mut set: libc::sigset_t = unsafe { mem::zeroed() };
    unsafe { libc::sigemptyset(&mut set) };
    for &signal in signals {
        unsafe { libc::sigaddset(&mut set, signal) };
    }
    set
}

fn single_threaded() -> io::Result<()> {
    if super::process::thread_count()? == 1 {
        Ok(())
    } else {
        Err(io::Error::other(
            "the signal boundary must be set up while the process is single-threaded",
        ))
    }
}

/// The mask every thread of the core keeps: the shutdown signals and the reader's stop signal.
pub fn inbox_mask() -> libc::sigset_t {
    signal_set(&[libc::SIGINT, libc::SIGTERM, STOP_SIGNAL])
}

/// Blocks [`inbox_mask`] on the only thread, so every later thread inherits it, then resets the
/// dispositions of those signals to the default action, as the Linux entry does. A launch from
/// a non-interactive shell's background job inherits `SIG_IGN` for `SIGINT`; an ignored signal
/// is discarded when it is sent, even while blocked, so it would never reach the reader (and the
/// observer would count a delivery nothing can consume). Blocked first, so the default action
/// can never run.
///
/// # Errors
/// The process already has more than one thread, or the mask or a disposition could not be set.
pub fn block_at_entry() -> io::Result<()> {
    single_threaded()?;
    let set = inbox_mask();
    // SAFETY: changes only the calling thread's mask.
    cvt_code(unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, ptr::null_mut()) })?;
    // SAFETY: a zeroed sigaction with SIG_DFL and an empty mask is a valid default action.
    let mut action: libc::sigaction = unsafe { mem::zeroed() };
    action.sa_sigaction = libc::SIG_DFL;
    unsafe { libc::sigemptyset(&mut action.sa_mask) };
    for signal in [libc::SIGINT, libc::SIGTERM, STOP_SIGNAL] {
        // SAFETY: installs the default action for a signal this thread blocks.
        cvt(unsafe { libc::sigaction(signal, &action, ptr::null_mut()) })?;
    }
    Ok(())
}

/// Whether `signal` is blocked on the calling thread.
///
/// # Errors
/// The mask could not be read.
pub fn is_blocked(signal: libc::c_int) -> io::Result<bool> {
    // SAFETY: reads the calling thread's mask into a local set.
    let mut current: libc::sigset_t = unsafe { mem::zeroed() };
    cvt_code(unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut current) })?;
    Ok(unsafe { libc::sigismember(&current, signal) } == 1)
}

fn index(signal: libc::c_int) -> Option<usize> {
    SHUTDOWN_SIGNALS.iter().position(|&s| s == signal)
}

/// Per-signal counts, in the order of [`SHUTDOWN_SIGNALS`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts([u64; 2]);

impl Counts {
    /// The count for `signal` (0 for a signal outside [`SHUTDOWN_SIGNALS`]).
    pub fn of(&self, signal: libc::c_int) -> u64 {
        index(signal).map_or(0, |i| self.0[i])
    }

    /// Adds one for `signal`; a signal outside [`SHUTDOWN_SIGNALS`] is ignored.
    pub fn add(&mut self, signal: libc::c_int) {
        if let Some(i) = index(signal) {
            self.0[i] += 1;
        }
    }

    fn add_n(&mut self, signal: libc::c_int, n: u64) {
        if let Some(i) = index(signal) {
            self.0[i] += n;
        }
    }
}

/// One observer's own kqueue registration and its running per-signal total of delivery
/// attempts.
pub struct SignalObserver {
    queue: OwnedFd,
    delivered: Counts,
}

impl SignalObserver {
    /// Registers `EVFILT_SIGNAL` for the shutdown signals on a new kqueue, then adds the signals
    /// pending on the only thread at this moment. Must run while the process is single-threaded
    /// (checked), after [`block_at_entry`], so that `sigpending` sees every pending signal.
    ///
    /// # Errors
    /// The process has more than one thread, or the kqueue could not be set up.
    pub fn at_entry() -> io::Result<Self> {
        single_threaded()?;
        // SAFETY: kqueue returns a new descriptor or -1.
        let raw = cvt(unsafe { libc::kqueue() })?;
        // SAFETY: the descriptor was just created and is owned here.
        let queue = unsafe { OwnedFd::from_raw_fd(raw) };
        cvt(unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) })?;
        let changes = SHUTDOWN_SIGNALS.map(|signal| libc::kevent {
            ident: signal as libc::uintptr_t,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: ptr::null_mut(),
        });
        // SAFETY: registers the changes; no events are returned.
        cvt(unsafe {
            libc::kevent(
                raw,
                changes.as_ptr(),
                changes.len() as libc::c_int,
                ptr::null_mut(),
                0,
                ptr::null(),
            )
        })?;
        // Registration first, then sigpending: a signal arriving between the two is reported by
        // both, which can only make the final check refuse, never miss one.
        let mut pending: libc::sigset_t = unsafe { mem::zeroed() };
        // SAFETY: writes the calling (only) thread's pending set.
        cvt(unsafe { libc::sigpending(&mut pending) })?;
        let mut delivered = Counts::default();
        for signal in SHUTDOWN_SIGNALS {
            if unsafe { libc::sigismember(&pending, signal) } == 1 {
                delivered.add(signal);
            }
        }
        Ok(Self { queue, delivered })
    }

    /// The kqueue, readable when a delivery attempt is waiting to be counted (for `poll`).
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.queue.as_fd()
    }

    /// Reads every waiting event without blocking and returns the running total, which never
    /// decreases.
    ///
    /// # Errors
    /// The kqueue could not be read.
    pub fn delivered(&mut self) -> io::Result<Counts> {
        let zero = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            // SAFETY: a zeroed kevent array is a valid output buffer.
            let mut events: [libc::kevent; 4] = unsafe { mem::zeroed() };
            let n = unsafe {
                libc::kevent(
                    self.queue.as_raw_fd(),
                    ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    &zero,
                )
            };
            if n < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            for event in &events[..n as usize] {
                if event.filter == libc::EVFILT_SIGNAL {
                    // `data` is the number of delivery attempts since the last read.
                    self.delivered
                        .add_n(event.ident as libc::c_int, event.data.max(1) as u64);
                }
            }
            if (n as usize) < events.len() {
                return Ok(self.delivered);
            }
        }
    }

    /// Reads every waiting event and restarts the running total at zero, for an observer taken
    /// over by a later inbox of a test process (the product takes one).
    ///
    /// # Errors
    /// The kqueue could not be read.
    #[doc(hidden)]
    pub fn restart_count(&mut self) -> io::Result<()> {
        self.delivered()?;
        self.delivered = Counts::default();
        Ok(())
    }

    /// The shutdown signals delivered but not consumed: a signal that is still pending, was
    /// forwarded but not read, or arrived after the reader stopped. A non-zero count forbids the
    /// exec.
    ///
    /// # Errors
    /// The kqueue could not be read.
    pub fn any_unconsumed(&mut self, consumed: &Counts) -> io::Result<bool> {
        let delivered = self.delivered()?;
        Ok(SHUTDOWN_SIGNALS
            .into_iter()
            .any(|s| delivered.of(s) > consumed.of(s)))
    }

    /// [`Self::any_unconsumed`], naming the signals.
    ///
    /// # Errors
    /// The kqueue could not be read.
    pub fn unconsumed(&mut self, consumed: &Counts) -> io::Result<Vec<libc::c_int>> {
        let delivered = self.delivered()?;
        Ok(SHUTDOWN_SIGNALS
            .into_iter()
            .filter(|&s| delivered.of(s) > consumed.of(s))
            .collect())
    }
}

/// The `sigwait` reader thread and the read end of its pipe.
pub struct SignalReader {
    thread: Option<JoinHandle<io::Result<()>>>,
    stopping: Arc<AtomicBool>,
    inbox: File,
    consumed: Counts,
}

fn sigwait(set: &libc::sigset_t) -> io::Result<libc::c_int> {
    let mut signal = 0;
    // SAFETY: waits for one signal of `set`, which this thread blocks.
    cvt_code(unsafe { libc::sigwait(set, &mut signal) })?;
    Ok(signal)
}

impl SignalReader {
    /// Starts the reader. The calling thread must already block [`inbox_mask`] (the new thread
    /// inherits it); otherwise a signal could take its default action.
    ///
    /// # Errors
    /// The mask is not blocked, or the pipe or the thread could not be created.
    pub fn start() -> io::Result<Self> {
        for signal in [libc::SIGINT, libc::SIGTERM, STOP_SIGNAL] {
            if !is_blocked(signal)? {
                return Err(io::Error::other(
                    "the shutdown signals must be blocked before the reader starts",
                ));
            }
        }
        let mut fds = [-1; 2];
        // SAFETY: writes two new descriptors.
        cvt(unsafe { libc::pipe(fds.as_mut_ptr()) })?;
        // SAFETY: both descriptors were just created and are owned here.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        for fd in [&read, &write] {
            cvt(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;
        }
        let stopping = Arc::new(AtomicBool::new(false));
        let thread = {
            let stopping = Arc::clone(&stopping);
            let write = File::from(write);
            std::thread::Builder::new()
                .name("signal-reader".into())
                .spawn(move || forward(&write, &stopping))?
        };
        Ok(Self {
            thread: Some(thread),
            stopping,
            inbox: File::from(read),
            consumed: Counts::default(),
        })
    }

    /// The pipe the lifecycle reads (for `poll` or an async reader).
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.inbox.as_fd()
    }

    /// Waits for the next forwarded signal and counts it as consumed. Returns `None` once the
    /// reader has stopped and everything it forwarded was read.
    ///
    /// # Errors
    /// The pipe could not be read.
    pub fn recv(&mut self) -> io::Result<Option<libc::c_int>> {
        let mut byte = [0_u8; 1];
        loop {
            match self.inbox.read(&mut byte) {
                Ok(0) => return Ok(None),
                Ok(_) => {
                    let signal = libc::c_int::from(byte[0]);
                    self.consumed.add(signal);
                    return Ok(Some(signal));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// What the lifecycle has consumed so far, per signal.
    pub fn consumed(&self) -> Counts {
        self.consumed
    }

    /// Stops the reader under the final fence: sends [`STOP_SIGNAL`] to the reader thread only,
    /// drains its pipe until the thread ends and closes the write end, then joins it. A signal it
    /// took but nobody read yet is latched (returned and counted as consumed), not dropped. A
    /// shutdown signal that arrives after this stays pending and survives an exec.
    ///
    /// # Errors
    /// The thread could not be signalled or failed, or the pipe could not be drained.
    pub fn stop(mut self) -> io::Result<(Vec<libc::c_int>, Counts)> {
        let latched = self.halt()?;
        Ok((latched, self.consumed))
    }

    // Draining comes before the join: under a signal flood the pipe can be full, and the reader
    // then blocks in its write and never reaches `sigwait` for the stop signal. Reading until end
    // of file frees that write, and end of file is the reader's exit (it owns the only write end),
    // so neither side waits on the other. The read end may be non-blocking (an async owner), so
    // an empty pipe waits in `poll`.
    fn halt(&mut self) -> io::Result<Vec<libc::c_int>> {
        let Some(thread) = self.thread.take() else {
            return Ok(Vec::new());
        };
        self.stopping.store(true, Ordering::SeqCst);
        // SAFETY: the thread is joinable (not joined yet), so its pthread_t is valid. ESRCH: it
        // already saw `stopping` after a forwarded signal and returned.
        match unsafe { libc::pthread_kill(thread.as_pthread_t(), STOP_SIGNAL) } {
            0 | libc::ESRCH => {}
            code => return Err(io::Error::from_raw_os_error(code)),
        }
        let mut latched = Vec::new();
        loop {
            match self.recv() {
                Ok(Some(signal)) => latched.push(signal),
                Ok(None) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_readable(self.inbox.as_fd())?;
                }
                Err(error) => return Err(error),
            }
        }
        thread
            .join()
            .map_err(|_| io::Error::other("the signal reader panicked"))??;
        Ok(latched)
    }
}

fn wait_readable(fd: BorrowedFd<'_>) -> io::Result<()> {
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: polls one owned descriptor without a timeout; the reader's exit ends the wait.
        if unsafe { libc::poll(&mut poll, 1, -1) } >= 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

impl Drop for SignalReader {
    fn drop(&mut self) {
        let _ = self.halt();
    }
}

fn forward(write: &File, stopping: &AtomicBool) -> io::Result<()> {
    use std::io::Write;
    let set = inbox_mask();
    loop {
        let signal = sigwait(&set)?;
        if signal == STOP_SIGNAL {
            if stopping.load(Ordering::SeqCst) {
                return Ok(());
            }
            // A stop signal from anywhere else is taken and ignored.
            continue;
        }
        let byte = u8::try_from(signal).map_err(|_| io::Error::other("signal out of range"))?;
        (&*write).write_all(&[byte])?;
        // A flood keeps a shutdown signal pending, and `sigwait` takes the lowest-numbered
        // pending signal first, so the stop signal alone could wait forever.
        if stopping.load(Ordering::SeqCst) {
            return Ok(());
        }
    }
}
