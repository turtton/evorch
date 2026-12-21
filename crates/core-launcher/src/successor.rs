//! Starting a core in place of one the caller has just stopped, with the launch
//! guard held the whole time.
//!
//! [`Launcher::connect_or_start`] arbitrates between clients that each want a
//! core. This module is for the one client that already holds the
//! [`LaunchGuard`] and starts the next core itself (an update that replaces the
//! running build). The guard is never released and taken again between the
//! stop and the start, so no other client can start a core in between.
//!
//! A successor is ready ([`Readiness::Ready`]) only when the process this
//! module spawned, still unreaped, is the one that answers the hello on the
//! core's socket. Nothing here kills a core it did not spawn, and nothing
//! releases the guard.
use crate::{CoreBinary, LaunchError, Launcher, Reap};
use core_instance::{InstanceError, LaunchGuard};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until};
use workbench_client::{ClientError, WorkbenchClient};
use workbench_protocol::handshake::RejectReason;

const POLL: Duration = Duration::from_millis(20);
const RENDERER_VAR: &str = "EVORCH_RENDERER_EXEC";
#[cfg(unix)]
const STORE: &str = "/nix/store";
/// Set by the GUI wrapper to the directory it appended to `PATH`, when it did.
const WRAPPER_MARK: &str = "EVORCH_WRAPPER_APPENDED_PATH";

/// Wait until no core owns the lifetime lock. `Ok(false)` if one still does
/// after `within`. The guard is only borrowed; it is never released.
pub async fn wait_lifetime_free(
    guard: &LaunchGuard,
    within: Duration,
) -> Result<bool, LaunchError> {
    // flock has no async notification source; the launcher polls it the same way.
    let deadline = Instant::now() + within;
    let mut tick = interval(POLL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        if guard.lifetime_available()? {
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tick.tick().await;
    }
}

/// What [`Successor::wait_ready`] saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// The spawned core answered the hello, either accepting it or refusing
    /// its version or capabilities; the kernel names it as the peer.
    Ready,
    /// The spawned core exited first. The failed start is counted against the
    /// crash budget (not when it exited with the "already running" code) and
    /// its stale sockets are removed. This is final: asking the same
    /// [`Successor`] again returns the same status without counting it again.
    Exited(ExitStatus),
    /// The spawned core is alive but did not answer in time. Nothing was killed.
    NotAnswering,
    /// A process other than the spawned core answered on the core's socket.
    OtherCore,
}

/// What [`Successor::reap_within`] achieved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reaped {
    Reaped,
    /// The process was signalled but is not known to have exited.
    NotReaped,
}

/// A core spawned by [`Launcher::spawn_under`]. Dropping it leaves the process
/// running and reaps it in the background once it exits, like a core started
/// by [`Launcher::connect_or_start`].
pub struct Successor {
    pid: u32,
    child: CoreChild,
    /// The exit already counted against the crash budget, so asking again
    /// cannot count it twice.
    exit: Option<ExitStatus>,
}

impl Launcher {
    /// Start `binary` under `guard`, after the checks [`Launcher::connect_or_start`]
    /// makes before its own spawn: the lifetime lock is seen free again, the
    /// binary is revalidated, a crash proved by stale sockets is counted, the
    /// start is admitted against the crash budget and the stale sockets are
    /// removed. The child inherits the guard's lock; the caller keeps holding it.
    /// A core that still owns the lifetime lock fails with
    /// [`InstanceError::AlreadyRunning`].
    pub fn spawn_under(
        &self,
        guard: &LaunchGuard,
        binary: &CoreBinary,
        env: &EnvPolicy,
    ) -> Result<Successor, LaunchError> {
        self.spawn_checked(guard, binary, env, true)
    }

    /// [`Launcher::spawn_under`] for a caller that has just confirmed the clean stop of the
    /// core that owned these sockets (its own stop request was sealed): the sockets that
    /// core left behind are removed but not counted as a crash. Everything else is checked
    /// exactly as in `spawn_under`, and a start still counts against the budget.
    pub fn spawn_after_clean_stop(
        &self,
        guard: &LaunchGuard,
        binary: &CoreBinary,
        env: &EnvPolicy,
    ) -> Result<Successor, LaunchError> {
        self.spawn_checked(guard, binary, env, false)
    }

    fn spawn_checked(
        &self,
        guard: &LaunchGuard,
        binary: &CoreBinary,
        env: &EnvPolicy,
        count_stale_as_crash: bool,
    ) -> Result<Successor, LaunchError> {
        debug_assert_eq!(guard.config().config_dir(), self.config.config_dir());
        if !guard.lifetime_available()? {
            return Err(InstanceError::AlreadyRunning.into());
        }
        let binary = self.prepare_spawn(guard, binary, count_stale_as_crash)?;
        let mut command = self.core_command(&binary);
        env.apply(&mut command);
        let child = guard.spawn(command)?;
        Ok(Successor {
            pid: child.id(),
            child: SharedChild::new(child),
            exit: None,
        })
    }

    /// Whether anyone answers the hello on a socket of this configuration.
    /// `None`: nobody (yet). `Some(pid)`: someone did, and the kernel names
    /// `pid` (itself `None` when unknown) as the process at the other end.
    async fn answering_peer(&self) -> Result<Option<Option<u32>>, LaunchError> {
        for (socket, _) in self.candidates()? {
            let (transport, peer_pid) = match crate::open_endpoint(&socket).await {
                Ok(Some(pair)) => pair,
                // A listener still starting can disappear between attempts.
                Ok(None) | Err(crate::diagnostics::connect::ConnectError::Transport(_)) => continue,
                Err(crate::diagnostics::connect::ConnectError::Io(error)) => {
                    return Err(error.into());
                }
            };
            return match WorkbenchClient::connect(transport, self.client.clone()).await {
                Ok(_) => Ok(Some(peer_pid)),
                // A refusal is an answer too, and names the same process.
                Err(ClientError::HandshakeRejected(r))
                    if matches!(
                        r.reason,
                        RejectReason::UnsupportedVersion | RejectReason::MissingCapabilities
                    ) =>
                {
                    Ok(Some(peer_pid))
                }
                // Gone mid-handshake, or still starting: not an answer.
                Err(_) => Ok(None),
            };
        }
        Ok(None)
    }
}

impl Successor {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The child exists and has not exited. A child whose status cannot be
    /// read is treated as gone.
    pub fn try_alive(&mut self) -> bool {
        self.child.alive()
    }

    fn exited(
        &mut self,
        launcher: &Launcher,
        guard: &LaunchGuard,
    ) -> Result<Option<ExitStatus>, LaunchError> {
        if let Some(status) = self.exit {
            return Ok(Some(status));
        }
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        // Exit code 2 is "another owner holds the lifetime lock": not a crash.
        if status.code() != Some(2) {
            launcher.record_crash(guard)?;
        }
        self.exit = Some(status);
        Ok(Some(status))
    }

    /// Wait up to `within` for this core to answer the hello, watching the
    /// process while it does. `guard` is the one passed to
    /// [`Launcher::spawn_under`]; it is used to count a failed start.
    pub async fn wait_ready(
        &mut self,
        launcher: &Launcher,
        guard: &LaunchGuard,
        within: Duration,
    ) -> Result<Readiness, LaunchError> {
        debug_assert_eq!(guard.config().config_dir(), launcher.config.config_dir());
        let deadline = sleep_until(Instant::now() + within);
        tokio::pin!(deadline);
        let mut tick = interval(POLL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        // One probe is kept across ticks so a slow hello is not restarted.
        let mut attempt = Some(Box::pin(launcher.answering_peer()));
        loop {
            tokio::select! {
                _ = &mut deadline => return Ok(Readiness::NotAnswering),
                _ = tick.tick() => {
                    if let Some(status) = self.exited(launcher, guard)? {
                        return Ok(Readiness::Exited(status));
                    }
                    if attempt.is_none() {
                        attempt = Some(Box::pin(launcher.answering_peer()));
                    }
                }
                answer = async {
                    match attempt.as_mut() {
                        Some(probe) => probe.await,
                        None => std::future::pending().await,
                    }
                } => {
                    attempt = None;
                    let Some(peer) = answer? else { continue };
                    // The answer says who spoke; the process must also still be ours.
                    if let Some(status) = self.exited(launcher, guard)? {
                        return Ok(Readiness::Exited(status));
                    }
                    return Ok(if peer == Some(self.pid) {
                        Readiness::Ready
                    } else {
                        Readiness::OtherCore
                    });
                }
            }
        }
    }

    /// On Unix request termination, then force it after `term_grace`.
    /// Windows terminates the owned child by handle. Both require
    /// observing its exit within the two bounded waits.
    pub async fn reap_within(&mut self, term_grace: Duration, kill_wait: Duration) -> Reaped {
        self.child.reap_within(term_grace, kill_wait).await
    }

    /// A handle to the process that outlives this value, for a holder that has to end it from
    /// another thread.
    pub fn handle(&self) -> CoreChild {
        self.child.clone()
    }

    /// Hand the child to a background reaper and leave it running.
    pub fn detach(self) {
        drop(self);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    Request,
    Force,
}

trait Process {
    fn has_exited(&mut self) -> bool;
    fn signal(&mut self, signal: Stop);
}

fn has_exited(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(Some(_)))
}

/// The process of a [`Successor`].
pub type CoreChild = SharedChild;

/// A Core or GUI process shared between the update task and the window
/// close handler. The last holder hands a live child to a background reaper.
#[derive(Clone)]
pub struct SharedChild(Arc<Mutex<Reap>>);

impl SharedChild {
    pub fn new(child: Child) -> Self {
        Self(Arc::new(Mutex::new(Reap(Some(child)))))
    }

    pub fn alive(&self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    pub async fn reap_within(&self, term_grace: Duration, kill_wait: Duration) -> Reaped {
        reap(&mut self.clone(), term_grace, kill_wait).await
    }

    fn with<T>(&self, f: impl FnOnce(&mut Child) -> T) -> T {
        let mut reap = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(reap.0.as_mut().expect("owned child"))
    }

    pub fn pid(&self) -> u32 {
        self.with(|child| child.id())
    }

    /// True only after a confirmed exit. A wait error cannot authorize a retry.
    pub fn has_exited(&self) -> bool {
        self.with(has_exited)
    }

    pub fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        self.with(|child| child.try_wait())
    }

    /// Force termination now, if the process is still there. Whether it has exited is read with
    /// [`Self::has_exited`].
    pub fn kill_now(&self) {
        self.signal_now(Stop::Force);
    }

    /// Send `signal` to a process that has not been reaped. Reaping happens only under this same
    /// lock (`try_wait` here, or the last holder's drop), and std remembers a reaped status, so a
    /// child another holder already collected is seen as gone and its number, which may by now
    /// name another process, is not signalled. Returns whether a signal was sent.
    fn signal_now(&self, signal: Stop) -> bool {
        self.with(|child| {
            if !matches!(child.try_wait(), Ok(None)) {
                return false;
            }
            #[cfg(unix)]
            {
                let signal = match signal {
                    Stop::Request => Signal::TERM,
                    Stop::Force => Signal::KILL,
                };
                match i32::try_from(child.id()).ok().and_then(Pid::from_raw) {
                    Some(pid) => kill_process(pid, signal).is_ok(),
                    None => false,
                }
            }
            #[cfg(windows)]
            {
                // The unready service has no console control channel.
                // Address the owned process handle even on the first request.
                let _ = signal;
                child.kill().is_ok()
            }
        })
    }
}

impl Process for SharedChild {
    fn has_exited(&mut self) -> bool {
        SharedChild::has_exited(self)
    }
    fn signal(&mut self, signal: Stop) {
        self.signal_now(signal);
    }
}

async fn reap(process: &mut impl Process, term_grace: Duration, kill_wait: Duration) -> Reaped {
    if process.has_exited() {
        return Reaped::Reaped;
    }
    process.signal(Stop::Request);
    if exits_within(process, term_grace).await {
        return Reaped::Reaped;
    }
    process.signal(Stop::Force);
    if exits_within(process, kill_wait).await {
        Reaped::Reaped
    } else {
        Reaped::NotReaped
    }
}

async fn exits_within(process: &mut impl Process, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if process.has_exited() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        sleep(POLL.min(deadline - now)).await;
    }
}

/// Environment adjustments for a process started from a replaced build, so it
/// does not carry the old build's settings forward.
///
/// - `EVORCH_RENDERER_EXEC` is removed when it is the running build's own
///   default (the `evorch-renderer` beside the running executable): the new
///   build then resolves its own. An explicit user setting is kept.
/// - The `bin` directory the old GUI wrapper appended to `PATH` is removed; the
///   wrapper of the new build appends its own. The GUI wrapper (flake.nix) clears
///   `EVORCH_WRAPPER_APPENDED_PATH` on every start and sets it to the appended directory only
///   when `PATH` really changed, because `makeWrapper --suffix` leaves a `PATH`
///   alone that already holds the directory. The last `PATH` entry is removed
///   only when the mark names exactly it and it is the `${evorch}/bin` the
///   running build links `evorch-js-worker` into. Without the mark (a wrapper
///   that does not set it, or nothing was appended) or on any mismatch `PATH` is
///   untouched, so another `evorch` the caller put on `PATH` always stays. The
///   mark itself is never passed on.
#[derive(Debug, Clone)]
pub struct EnvPolicy {
    renderer_default: Option<PathBuf>,
    wrapper_bin: Option<PathBuf>,
}

/// Adopt the inherited Windows report writer at process entry.
///
/// # Safety
/// Only the main thread may call this, once and before any use of stdin.
#[cfg(windows)]
pub unsafe fn take_gui_report() -> io::Result<std::fs::File> {
    // SAFETY: the caller has exclusive ownership at process entry.
    let file = unsafe { windows_security::startup::take_stdin()? };
    windows_security::startup::require_pipe_writer(&file)?;
    Ok(file)
}

impl EnvPolicy {
    /// Common command for opening a verified GUI from an update or a
    /// later notice. A takeover adds its private report pipe afterwards.
    pub fn gui_command(&self, gui: &Path, config_dir: &Path) -> Command {
        use std::process::Stdio;
        let mut command = Command::new(gui);
        command
            .arg("--config-dir")
            .arg(config_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.apply(&mut command);
        #[cfg(windows)]
        windows_security::startup::hide_console(&mut command);
        command
    }

    pub fn current() -> Self {
        let exe = std::env::current_exe().ok();
        Self {
            #[cfg(windows)]
            wrapper_bin: None,
            #[cfg(unix)]
            wrapper_bin: exe
                .as_deref()
                .and_then(|exe| wrapper_bin(exe, Path::new(STORE))),
            #[cfg(windows)]
            renderer_default: exe
                .as_deref()
                .map(windows_security::installation::renderer_for),
            #[cfg(unix)]
            renderer_default: exe.map(|exe| exe.with_file_name("evorch-renderer")),
        }
    }

    pub fn apply(&self, command: &mut Command) {
        self.apply_to(command, |name| std::env::var_os(name));
    }

    fn matches_default(value: &Path, default: &Path) -> bool {
        #[cfg(windows)]
        if windows_security::installation::same_name(value, default).is_ok() {
            return true;
        }
        value == default
    }

    fn apply_to(&self, command: &mut Command, var: impl Fn(&str) -> Option<OsString>) {
        if let (Some(value), Some(default)) = (var(RENDERER_VAR), &self.renderer_default)
            && Self::matches_default(Path::new(&value), default)
        {
            command.env_remove(RENDERER_VAR);
        }
        command.env_remove(WRAPPER_MARK);
        if let (Some(bin), Some(mark), Some(path)) =
            (&self.wrapper_bin, var(WRAPPER_MARK), var("PATH"))
            && Path::new(&mark) == bin
        {
            let mut entries: Vec<PathBuf> = std::env::split_paths(&path).collect();
            if entries.last() == Some(bin) {
                entries.pop();
                if let Ok(joined) = std::env::join_paths(entries) {
                    command.env("PATH", joined);
                }
            }
        }
    }
}

/// The `bin` directory of the store derivation behind the running build's
/// `evorch-js-worker` link, when that link resolves into `store`.
#[cfg(unix)]
fn wrapper_bin(exe: &Path, store: &Path) -> Option<PathBuf> {
    let worker = std::fs::canonicalize(exe.with_file_name("evorch-js-worker")).ok()?;
    worker.starts_with(store).then_some(())?;
    worker.parent().map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::VecDeque, ffi::OsStr, fs};

    // Given: a child that one holder has reaped
    // When: another holder asks for a signal
    // Then: none is sent, since its number may already name another process
    #[test]
    fn a_child_that_another_holder_reaped_is_not_signalled() {
        #[cfg(windows)]
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "successor::tests::wait_for_termination"])
            .env("EVORCH_SUCCESSOR_FIXTURE", "wait")
            .spawn()
            .unwrap();
        #[cfg(unix)]
        let child = std::process::Command::new("sleep")
            .arg("3600")
            .spawn()
            .unwrap();
        let first = SharedChild::new(child);
        let second = first.clone();
        assert!(first.signal_now(Stop::Force), "a live child is signalled");
        first.with(|child| child.wait()).unwrap();
        assert!(!second.signal_now(Stop::Force), "a reaped child is not");
        assert!(second.has_exited());
    }

    #[cfg(windows)]
    #[test]
    fn wait_for_termination() {
        if std::env::var_os("EVORCH_SUCCESSOR_FIXTURE").as_deref() == Some(OsStr::new("wait")) {
            std::thread::sleep(Duration::from_secs(60));
        }
    }

    struct Fake {
        /// Signals that make it exit, in the order they arrive.
        exits_on: Option<Stop>,
        never: bool,
        signals: Vec<Stop>,
        exited: bool,
    }
    impl Fake {
        fn new(exits_on: Option<Stop>) -> Self {
            Self {
                exits_on,
                never: exits_on.is_none(),
                signals: Vec::new(),
                exited: false,
            }
        }
    }
    impl Process for Fake {
        fn has_exited(&mut self) -> bool {
            self.exited
        }
        fn signal(&mut self, signal: Stop) {
            self.signals.push(signal);
            if !self.never && self.exits_on == Some(signal) {
                self.exited = true;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reaping_escalates_from_term_to_kill_and_reports_a_process_that_survives() {
        let (term, kill, ten) = (Stop::Request, Stop::Force, Duration::from_secs(10));
        let mut obeys = Fake::new(Some(term));
        assert_eq!(reap(&mut obeys, ten, ten).await, Reaped::Reaped);
        assert_eq!(obeys.signals, [term]);

        let mut ignores_term = Fake::new(Some(kill));
        assert_eq!(reap(&mut ignores_term, ten, ten).await, Reaped::Reaped);
        assert_eq!(ignores_term.signals, [term, kill]);

        let mut unkillable = Fake::new(None);
        assert_eq!(reap(&mut unkillable, ten, ten).await, Reaped::NotReaped);
        assert_eq!(unkillable.signals, [term, kill]);

        let mut gone = Fake::new(None);
        gone.exited = true;
        assert_eq!(reap(&mut gone, ten, ten).await, Reaped::Reaped);
        assert!(gone.signals.is_empty());
    }

    fn env(values: &[(&str, &OsStr)]) -> impl Fn(&str) -> Option<OsString> {
        let values: VecDeque<(String, OsString)> = values
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_os_string()))
            .collect();
        move |name| {
            values
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }
    fn changes(command: &Command) -> Vec<(OsString, Option<OsString>)> {
        command
            .get_envs()
            .filter(|(k, _)| *k != OsStr::new(WRAPPER_MARK))
            .map(|(k, v)| (k.to_owned(), v.map(OsStr::to_owned)))
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn windows_successor_uses_the_new_bundle_unless_explicitly_overridden() {
        let policy = EnvPolicy::current();
        let exe = std::env::current_exe().unwrap();
        let installed = exe.with_file_name("renderer").join("evorch-renderer.exe");
        assert_eq!(
            policy.renderer_default.as_deref(),
            Some(installed.as_path())
        );
        let policy = EnvPolicy {
            renderer_default: Some(r"\\?\C:\Old\renderer\evorch-renderer.exe".into()),
            wrapper_bin: None,
        };
        let mut own = Command::new("x");
        policy.apply_to(
            &mut own,
            env(&[(
                RENDERER_VAR,
                OsStr::new("c:/old/renderer/evorch-renderer.exe"),
            )]),
        );
        assert_eq!(changes(&own), [(RENDERER_VAR.into(), None)]);
        let mut explicit = Command::new("x");
        policy.apply_to(
            &mut explicit,
            env(&[(
                RENDERER_VAR,
                OsStr::new(r"C:\Other\renderer\evorch-renderer.exe"),
            )]),
        );
        assert!(changes(&explicit).is_empty());
    }

    #[test]
    fn the_running_builds_own_renderer_default_is_dropped_and_an_explicit_one_is_kept() {
        let policy = EnvPolicy {
            renderer_default: Some("/old/app/evorch-renderer".into()),
            wrapper_bin: None,
        };
        let mut own = Command::new("x");
        policy.apply_to(
            &mut own,
            env(&[(RENDERER_VAR, OsStr::new("/old/app/evorch-renderer"))]),
        );
        assert_eq!(changes(&own), [(RENDERER_VAR.into(), None)]);

        let mut explicit = Command::new("x");
        policy.apply_to(
            &mut explicit,
            env(&[(RENDERER_VAR, OsStr::new("/user/renderer"))]),
        );
        assert!(changes(&explicit).is_empty());

        let mut unset = Command::new("x");
        policy.apply_to(&mut unset, env(&[]));
        assert!(changes(&unset).is_empty());
    }

    /// U: the caller has no evorch CLI; O: the old build's `bin`; C: a CLI the
    /// caller put on `PATH` (e.g. `evorch-with-cef`, which also holds an
    /// `evorch-core`).
    #[test]
    fn the_old_bin_leaves_path_only_when_the_wrapper_marked_that_it_appended_it() {
        let dir = tempfile::tempdir().unwrap();
        let bin = |name: &str| {
            let bin = dir.path().join(name).join("bin");
            fs::create_dir_all(&bin).unwrap();
            fs::write(bin.join("evorch-core"), "").unwrap();
            bin
        };
        let (old, caller, other) = (bin("old-evorch"), bin("evorch-with-cef"), bin("coreutils"));
        let policy = EnvPolicy {
            renderer_default: None,
            wrapper_bin: Some(old.clone()),
        };
        let run = |entries: &[&PathBuf], mark: Option<&OsStr>| {
            let path = std::env::join_paths(entries).unwrap();
            let mut command = Command::new("x");
            let mut vars = vec![("PATH", path.as_os_str())];
            vars.extend(mark.map(|mark| (WRAPPER_MARK, mark)));
            policy.apply_to(&mut command, env(&vars));
            changes(&command)
        };
        let path_of =
            |entries: &[&PathBuf]| ("PATH".into(), Some(std::env::join_paths(entries).unwrap()));

        // U: appended and marked. The old bin goes; nothing else is left to find it by.
        assert_eq!(
            run(&[&other, &old], Some(old.as_os_str())),
            [path_of(&[&other])]
        );
        // U:O with no mark: the wrapper added nothing (the caller's own entry), so it stays.
        assert!(run(&[&other, &old], None).is_empty());
        // C:U: appended and marked. The caller's CLI stays, ahead of everything.
        assert_eq!(
            run(&[&caller, &other, &old], Some(old.as_os_str())),
            [path_of(&[&caller, &other])]
        );
        // A mark that names another directory, or an entry that is not last: untouched.
        assert!(run(&[&other, &old], Some(caller.as_os_str())).is_empty());
        assert!(run(&[&old, &other], Some(old.as_os_str())).is_empty());
        // An empty PATH value after removal is still a value, not "unset".
        assert_eq!(run(&[&old], Some(old.as_os_str())), [path_of(&[])]);

        // The old bin is not known (not a wrapped store build): PATH is not examined.
        let mut unknown = Command::new("x");
        let path = std::env::join_paths([&other, &old]).unwrap();
        EnvPolicy {
            renderer_default: None,
            wrapper_bin: None,
        }
        .apply_to(
            &mut unknown,
            env(&[("PATH", &path), (WRAPPER_MARK, old.as_os_str())]),
        );
        assert!(changes(&unknown).is_empty());
    }

    #[test]
    fn the_mark_never_reaches_the_new_process() {
        let policy = EnvPolicy {
            renderer_default: None,
            wrapper_bin: None,
        };
        for mark in [None, Some(OsStr::new("/old/bin"))] {
            let mut command = Command::new("x");
            let vars: Vec<_> = mark.map(|mark| (WRAPPER_MARK, mark)).into_iter().collect();
            policy.apply_to(&mut command, env(&vars));
            let removed = command
                .get_envs()
                .find(|(name, _)| *name == OsStr::new(WRAPPER_MARK));
            assert_eq!(removed, Some((OsStr::new(WRAPPER_MARK), None)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_wrapper_bin_is_found_through_the_workers_link_into_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        let bin = store.join("aaa-evorch/bin");
        let app = dir.path().join("store/ddd-gui/libexec/gui");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&app).unwrap();
        fs::write(bin.join("evorch-js-worker"), "").unwrap();
        std::os::unix::fs::symlink(bin.join("evorch-js-worker"), app.join("evorch-js-worker"))
            .unwrap();
        let expected = fs::canonicalize(&bin).unwrap();
        let store = fs::canonicalize(&store).unwrap();

        assert_eq!(wrapper_bin(&app.join("evorch-gui"), &store), Some(expected));
        // Not linked, or linked outside the store: nothing is known.
        assert_eq!(
            wrapper_bin(&bin.join("evorch-gui"), &dir.path().join("elsewhere")),
            None
        );
        assert_eq!(wrapper_bin(&dir.path().join("evorch-gui"), &store), None);
    }
}
