use super::ProjectLimit;
use crate::SpawnLedger;
use crate::owned::OwnedCommand;
use process_guard::{LaunchCleanupUnconfirmed, ReadyHelper};
#[cfg(test)]
use project_resolution::Resolution;
use project_resolution::{ProjectCache, ResolverWorker};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    io::{self, ErrorKind},
    num::NonZeroU32,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

mod project_resolution;

const PREPARE: Duration = Duration::from_secs(2);
const PLACEMENT: Duration = Duration::from_millis(500);
const REAP: Duration = Duration::from_millis(100);
const PERIOD: u64 = 100_000;
const DEST: &str = "org.freedesktop.systemd1";
const SERVICE: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
const SLICE: &str = "org.freedesktop.systemd1.Slice";
const RETIRED: u8 = 1 << 6;
const DISABLED: u8 = 1 << 7;
const _: () = assert!(StaleManager::ALL.len() <= RETIRED.trailing_zeros() as usize);

pub(super) struct Budget {
    name: String,
    cores: NonZeroU32,
    project_limit: Arc<ProjectLimit>,
    state: Mutex<State>,
    capability: Capability,
    ledger: SpawnLedger,
    #[cfg(test)]
    start_project: fn(ResolverWorker, PathBuf, Arc<ProjectLimit>, NonZeroU32),
    #[cfg(test)]
    wait_project: Option<Box<ProjectWait>>,
}

#[cfg(test)]
type ProjectWait = dyn Fn(&Resolution, Instant) -> (Option<NonZeroU32>, Instant) + Send + Sync;

type Capability = Arc<Mutex<ManagerState>>;

#[derive(Debug, Default)]
struct ManagerState {
    backend: Option<Result<Backend, ()>>,
    warned_stale: HashSet<StaleManager>,
}

#[derive(Default)]
struct State {
    projects: ProjectCache,
    verified: HashMap<String, Stamp>,
    warned: HashSet<String>,
}

#[derive(Clone, Debug)]
struct Backend {
    manager: Arc<dyn Manager>,
    fs: PathBuf,
    app: PathBuf,
    // Shared by clones of this discovery, not across rediscoveries.
    failures: Arc<AtomicU8>,
}

trait Manager: fmt::Debug + Send + Sync {
    fn busctl(
        &self,
        args: &[&str],
        deadline: Instant,
        reap_deadline: Instant,
    ) -> io::Result<String>;
}

#[derive(Debug)]
struct HostManager {
    busctl: PathBuf,
    address: String,
    destination: String,
}

#[derive(Clone, Debug)]
struct Slice {
    name: String,
    cg: PathBuf,
    cores: NonZeroU32,
    description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp(u64, u64);

#[derive(Clone, Debug)]
pub(crate) struct Placement {
    backend: Backend,
    capability: Capability,
    parent: Slice,
    project: Option<Slice>,
    ledger: SpawnLedger,
}

impl Budget {
    pub(super) fn new(
        identity: &str,
        cores: NonZeroU32,
        project_limit: Arc<ProjectLimit>,
        ledger: SpawnLedger,
    ) -> Self {
        // The identity comes from ConfigIdentity, not a project or a tool argument.
        assert!(identity.len() == 64 && identity.bytes().all(|b| b.is_ascii_hexdigit()));
        Self {
            name: format!("app-evorch{identity}"),
            cores,
            project_limit,
            state: Mutex::default(),
            capability: Capability::default(),
            ledger,
            #[cfg(test)]
            start_project: ResolverWorker::start,
            #[cfg(test)]
            wait_project: None,
        }
    }

    fn lock_state(&self, deadline: Instant) -> io::Result<MutexGuard<'_, State>> {
        loop {
            remaining(deadline)?;
            match self.state.try_lock() {
                Ok(state) => return Ok(state),
                Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
                Err(TryLockError::WouldBlock) => pause(deadline)?,
            }
        }
    }

    fn backend(
        &self,
        state: &mut State,
        discover: impl FnOnce() -> io::Result<Backend>,
    ) -> io::Result<Option<Backend>> {
        let cached = {
            let capability = lock_capability(&self.capability);
            match capability.backend.clone() {
                Some(Ok(backend)) => reconcile_placement(capability, backend, self.cores, None),
                other => other,
            }
        };
        if let Some(cached) = cached {
            return Ok(cached.ok());
        }
        // The prepare state serializes discovery; placement must not wait for it.
        match discover() {
            Ok(backend) => {
                state.verified.clear();
                lock_capability(&self.capability).backend = Some(Ok(backend.clone()));
                Ok(Some(backend))
            }
            Err(error) if unconfirmed(&error) => Err(error),
            Err(error) => {
                let capability = lock_capability(&self.capability);
                // Only failures of a previously verified backend populate this set.
                let recovering = !capability.warned_stale.is_empty();
                if permanent(&error) || (!recovering && absent_initial_manager(&error)) {
                    disable(capability, None, self.cores, &error);
                } else if let Some(reason) = stale_manager(&error).filter(|_| recovering) {
                    invalidate(capability, None, self.cores, reason, &error);
                } else {
                    drop(capability);
                    tracing::warn!(%error, cores = %self.cores, "sandbox shell CPU quota unavailable");
                }
                Ok(None)
            }
        }
    }

    pub(super) fn prepare(&self, root: Option<&Path>) -> io::Result<Option<Placement>> {
        self.prepare_with(root, Backend::discover)
    }

    fn prepare_with(
        &self,
        root: Option<&Path>,
        discover: impl FnOnce(Instant) -> io::Result<Backend>,
    ) -> io::Result<Option<Placement>> {
        match self.prepare_until(root, Instant::now() + PREPARE, discover) {
            Err(error) if error.kind() == ErrorKind::TimedOut => {
                tracing::warn!(%error, cores = %self.cores, "sandbox shell CPU quota preparation timed out");
                Ok(None)
            }
            result => manager_cleanup(result, &self.ledger),
        }
    }

    fn prepare_until(
        &self,
        root: Option<&Path>,
        deadline: Instant,
        discover: impl FnOnce(Instant) -> io::Result<Backend>,
    ) -> io::Result<Option<Placement>> {
        let mut state = self.lock_state(deadline)?;
        let Some(backend) = self.backend(&mut state, || discover(deadline))? else {
            return Ok(None);
        };
        if !is_current(&self.capability, &backend) {
            return Ok(None);
        }
        let parent = Slice::new(&self.name, &backend.app, self.cores);
        if let Err(error) = backend.ensure_slice(&parent, &mut state.verified, deadline) {
            if unconfirmed(&error) {
                return Err(error);
            }
            if backend.record_failure(&error) {
                reconcile_placement(
                    lock_capability(&self.capability),
                    backend,
                    self.cores,
                    Some(&error),
                );
            } else if state.warned.insert(parent.name.clone()) {
                tracing::warn!(%error, cores = %self.cores, "sandbox shell CPU quota parent could not be verified");
            }
            return Ok(None);
        }
        if Instant::now() >= deadline || !parent.matches(&backend.fs) || Instant::now() >= deadline
        {
            return Ok(None);
        }
        let mut placement = Placement {
            backend,
            capability: self.capability.clone(),
            parent,
            project: None,
            ledger: self.ledger.clone(),
        };
        let Some(root) = root else {
            return Ok(Some(placement));
        };
        let Some((cell, worker)) = state.projects.claim(root) else {
            return Ok(Some(placement));
        };
        // Neither starting the worker (which may synchronously drop it on
        // failure) nor waiting for it holds a prepare or result lock.
        drop(state);
        if let Some(worker) = worker {
            if Instant::now() >= deadline {
                return Ok(Some(placement));
            }
            #[cfg(test)]
            let start = self.start_project;
            #[cfg(not(test))]
            let start = ResolverWorker::start;
            start(
                worker,
                root.to_owned(),
                self.project_limit.clone(),
                self.cores,
            );
        }
        #[cfg(test)]
        let (resolved, deadline) = match &self.wait_project {
            Some(wait) => wait(&cell, deadline),
            None => (cell.wait_until(deadline), deadline),
        };
        #[cfg(not(test))]
        let resolved = cell.wait_until(deadline);
        let Some(cores) = resolved else {
            return Ok(Some(placement));
        };
        let backend = &placement.backend;
        if cores == self.cores {
            return Ok(
                (Instant::now() >= deadline || is_current(&self.capability, backend))
                    .then_some(placement),
            );
        }
        let Ok(mut state) = self.lock_state(deadline) else {
            // The parent was already prepared before the wait. Do not let
            // prepare_with convert a project-only timeout into no placement.
            return Ok(Some(placement));
        };
        if !is_current(&self.capability, backend) || !placement.parent.matches(&backend.fs) {
            return Ok(None);
        }
        let id = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        let leaf = Slice::new(&format!("{}-p{id}", self.name), &placement.parent.cg, cores);
        if !state.warned.contains(&leaf.name) {
            match backend.ensure_slice(&leaf, &mut state.verified, deadline) {
                Ok(()) if Instant::now() < deadline => placement.project = Some(leaf),
                Ok(()) => {}
                Err(error) if unconfirmed(&error) => return Err(error),
                Err(error) => {
                    if stale_manager(&error).is_some() || access_denied(&error) {
                        backend.record_failure(&error);
                        reconcile_placement(
                            lock_capability(&self.capability),
                            placement.backend,
                            self.cores,
                            Some(&error),
                        );
                        return Ok(None);
                    }
                    if permanent(&error) {
                        state.warned.insert(leaf.name);
                    }
                    tracing::warn!(%error, project = %root.display(), %cores,
                        "sandbox project CPU quota unavailable; using common parent only");
                }
            }
        }
        Ok(Some(placement))
    }
}

fn permanent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::PermissionDenied | ErrorKind::Unsupported
    )
}

fn lock_capability(capability: &Capability) -> MutexGuard<'_, ManagerState> {
    capability
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn try_lock_capability(capability: &Capability) -> Option<MutexGuard<'_, ManagerState>> {
    match capability.try_lock() {
        Ok(state) => Some(state),
        Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

impl ManagerState {
    fn is_current(&self, backend: &Backend) -> bool {
        self.backend.as_ref().is_some_and(|current| {
            current
                .as_ref()
                .is_ok_and(|b| Arc::ptr_eq(&b.failures, &backend.failures))
        })
    }
}

fn is_current(capability: &Capability, backend: &Backend) -> bool {
    lock_capability(capability).is_current(backend) && backend.failures.load(Ordering::Acquire) == 0
}

fn disable(
    mut capability: MutexGuard<'_, ManagerState>,
    backend: Option<&Backend>,
    cores: NonZeroU32,
    error: &io::Error,
) {
    if backend.map_or(capability.backend.is_none(), |b| capability.is_current(b)) {
        capability.backend = Some(Err(()));
        drop(capability);
        tracing::warn!(%error, %cores, "sandbox shell CPU quota unavailable");
    }
}

fn invalidate(
    mut capability: MutexGuard<'_, ManagerState>,
    backend: Option<&Backend>,
    cores: NonZeroU32,
    reason: StaleManager,
    error: &io::Error,
) {
    if backend.map_or(capability.backend.is_none(), |b| capability.is_current(b)) {
        capability.backend = None;
        let warn = capability.warned_stale.insert(reason);
        drop(capability);
        if warn {
            tracing::warn!(%error, %cores, "sandbox CPU quota user manager will be rediscovered");
        }
    }
}

fn reconcile_placement(
    capability: MutexGuard<'_, ManagerState>,
    backend: Backend,
    cores: NonZeroU32,
    original: Option<&io::Error>,
) -> Option<Result<Backend, ()>> {
    if !capability.is_current(&backend) {
        return capability.backend.clone();
    }
    if backend.failures.load(Ordering::Acquire) == 0 {
        return Some(Ok(backend));
    }
    #[cfg(test)]
    if let Some(report) = tests::BEFORE_GENERATION_RETIREMENT.take() {
        report();
    }

    // Recorders do not take this lock. Include every failure ordered before
    // retirement, not just those visible at the initial observation.
    let flags = backend.failures.fetch_or(RETIRED, Ordering::AcqRel);
    if flags & DISABLED != 0 {
        let deferred = io::Error::other("previous scope registration was denied or unsupported");
        disable(
            capability,
            Some(&backend),
            cores,
            original
                .filter(|error| permanent(error))
                .unwrap_or(&deferred),
        );
        Some(Err(()))
    } else {
        let reason = StaleManager::ALL
            .into_iter()
            .find(|r| flags & r.flag() != 0)
            .expect("a retired generation has a recorded failure");
        let deferred = io::Error::other(format!(
            "previous scope registration reported stale {reason:?}"
        ));
        invalidate(
            capability,
            Some(&backend),
            cores,
            reason,
            original
                .filter(|error| stale_manager(error) == Some(reason))
                .unwrap_or(&deferred),
        );
        None
    }
}

impl Placement {
    fn current(&self) -> bool {
        try_lock_capability(&self.capability).is_some_and(|state| state.is_current(&self.backend))
            && self.backend.failures.load(Ordering::Acquire) == 0
    }

    pub(crate) fn place(
        &self,
        helper: ReadyHelper<'_>,
        ready: Instant,
        h: Instant,
    ) -> io::Result<()> {
        if !self.current() {
            return Ok(());
        }
        let pid = helper.live_pid()?;
        let end = (ready + PLACEMENT).min(h - PLACEMENT);
        self.finish(self.attach(pid, end - REAP, end), ready)
    }

    fn finish(&self, result: io::Result<()>, ready: Instant) -> io::Result<()> {
        match result {
            Ok(()) => tracing::debug!(
                elapsed_ms = ready.elapsed().as_secs_f64() * 1000.0,
                "sandbox shell CPU placement confirmed"
            ),
            Err(error) if unconfirmed(&error) => return manager_cleanup(Err(error), &self.ledger),
            Err(error) if self.backend.record_failure(&error) => {
                if let Some(state) = try_lock_capability(&self.capability) {
                    reconcile_placement(
                        state,
                        self.backend.clone(),
                        self.parent.cores,
                        Some(&error),
                    );
                }
            }
            Err(error) => tracing::warn!(%error, cores = %self.parent.cores,
                "sandbox shell CPU placement unconfirmed; continuing launch"),
        }
        Ok(())
    }

    fn attach(&self, pid: u32, cli_deadline: Instant, end: Instant) -> io::Result<()> {
        remaining(cli_deadline)?;
        let pid = pid.to_string();
        let proc = Path::new("/proc").join(&pid).join("cgroup");
        let target = self.project.as_ref().unwrap_or(&self.parent);
        let scope = format!("evorch-shell-{}.scope", uuid::Uuid::new_v4().simple());
        let expected = target.cg.join(&scope);
        // A different inherited cgroup (or a newly tightened ancestor) may
        // not bypass its outer limit on the strength of a cached preflight.
        check_outer(&self.backend.fs, &unified(&proc)?, &expected)?;
        if !self.current() {
            return Err(io::Error::other(
                "CPU quota manager changed before scope registration",
            ));
        }
        self.backend.manager.call(
            "StartTransientUnit",
            "ssa(sv)a(sa(sv))",
            &[
                &scope,
                "fail",
                "3",
                "CollectMode",
                "s",
                "inactive-or-failed",
                "Slice",
                "s",
                &target.name,
                "PIDs",
                "au",
                "1",
                &pid,
                "0",
            ],
            end,
        )?;
        loop {
            remaining(end)?;
            if unified(&proc)? == expected {
                if self.parent.matches(&self.backend.fs) && target.matches(&self.backend.fs) {
                    return remaining(end).map(|_| ());
                }
                return Err(io::Error::other(
                    "CPU quota changed after scope registration",
                ));
            }
            pause(end)?;
        }
    }
}

impl Slice {
    fn new(stem: &str, parent: &Path, cores: NonZeroU32) -> Self {
        let name = format!("{stem}.slice");
        Self {
            cg: parent.join(&name),
            description: format!("evorch sandbox CPU budget {name}"),
            name,
            cores,
        }
    }

    fn verify(&self, root: &Path) -> io::Result<Stamp> {
        let path = under(root, &self.cg);
        let stamp = fs::metadata(&path)?;
        let (quota, period) = cpu_max(&fs::read_to_string(path.join("cpu.max"))?)?;
        if quota == Some(u64::from(self.cores.get()) * PERIOD) && period == PERIOD {
            Ok(Stamp(stamp.dev(), stamp.ino()))
        } else {
            Err(io::Error::other(format!(
                "unexpected cpu.max for {}",
                self.name
            )))
        }
    }
    fn matches(&self, root: &Path) -> bool {
        self.verify(root).is_ok()
    }
}

impl Backend {
    fn new(manager: Arc<dyn Manager>, fs: PathBuf, app: PathBuf) -> Self {
        Self {
            manager,
            fs,
            app,
            failures: Arc::default(),
        }
    }

    fn record_failure(&self, error: &io::Error) -> bool {
        let flag = if permanent(error) {
            DISABLED
        } else if let Some(reason) = stale_manager(error) {
            reason.flag()
        } else {
            return false;
        };
        self.failures.fetch_or(flag, Ordering::Release);
        true
    }

    fn discover(deadline: Instant) -> io::Result<Self> {
        let fs = cgroup_mount(&fs::read_to_string("/proc/self/mountinfo")?).map_err(unsupported)?;
        let manager = HostManager::discover(deadline)?;
        let owner = manager.destination.clone();
        Self::discover_at(
            fs,
            Path::new("/proc"),
            std::process::id(),
            Arc::new(manager),
            &owner,
            deadline,
            |pid| pidfd_info(Path::new("/proc"), pid),
        )
    }

    fn discover_at(
        fs: PathBuf,
        proc: &Path,
        core: u32,
        manager: Arc<dyn Manager>,
        owner: &str,
        deadline: Instant,
        fdinfo: impl Fn(u32) -> io::Result<String>,
    ) -> io::Result<Self> {
        let path = manager
            .get(SERVICE, MANAGER, "ControlGroup", deadline)
            .map_err(|error| context(error, "cannot read user manager ControlGroup"))?;
        let cg = cgroup_path(bus_string(&path, "s")?)?;
        let pid = manager.busctl(
            &[
                "call",
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetConnectionUnixProcessID",
                "s",
                owner,
            ],
            deadline - REAP,
            deadline,
        )?;
        verify_manager_pid(proc, core, &cg, &pid, fdinfo).map_err(unsupported)?;
        let app = cg.join("app.slice");
        let source = unified(&proc.join("self/cgroup")).map_err(unsupported)?;
        check_outer(&fs, &source, &app).map_err(unsupported)?;
        if !controllers(&under(&fs, &cg))?
            .split_whitespace()
            .any(|c| c == "cpu")
        {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "CPU controller is not delegated to the user manager",
            ));
        }
        Ok(Self::new(manager, fs, app))
    }

    fn ensure_slice(
        &self,
        slice: &Slice,
        verified: &mut HashMap<String, Stamp>,
        deadline: Instant,
    ) -> io::Result<()> {
        remaining(deadline)?;
        if let Some(stamp) = verified.get(&slice.name)
            && slice.verify(&self.fs).is_ok_and(|got| got == *stamp)
        {
            return Ok(());
        }
        verified.remove(&slice.name);
        let quota = (u64::from(slice.cores.get()) * 1_000_000).to_string();
        let period = PERIOD.to_string();
        let properties = [
            "CPUQuotaPerSecUSec",
            "t",
            &quota,
            "CPUQuotaPeriodUSec",
            "t",
            &period,
        ];
        match self.manager.call("GetUnit", "s", &[&slice.name], deadline) {
            Ok(reply) => {
                let object = bus_string(&reply, "o")?;
                if !object.starts_with("/org/freedesktop/systemd1/unit/")
                    || !object
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_".contains(&b))
                {
                    return Err(io::Error::other("invalid systemd unit object path"));
                }
                let transient = self.manager.get(object, UNIT, "Transient", deadline)?;
                let description = self.manager.get(object, UNIT, "Description", deadline)?;
                let group = self.manager.get(object, SLICE, "ControlGroup", deadline)?;
                if transient != "b true"
                    || bus_string(&description, "s")? != slice.description
                    || cgroup_path(bus_string(&group, "s")?)? != slice.cg
                {
                    return Err(io::Error::other(format!(
                        "slice ownership not confirmed: {}",
                        slice.name
                    )));
                }
                if !slice.matches(&self.fs) {
                    let mut args = vec![slice.name.as_str(), "true", "2"];
                    args.extend(properties);
                    self.manager
                        .call("SetUnitProperties", "sba(sv)", &args, deadline)?;
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                // Fail mode prevents an ambiguous lookup error from replacing a unit.
                let mut args = vec![
                    slice.name.as_str(),
                    "fail",
                    "4",
                    "Description",
                    "s",
                    &slice.description,
                    "CollectMode",
                    "s",
                    "inactive-or-failed",
                ];
                args.extend(properties);
                args.push("0");
                self.manager
                    .call("StartTransientUnit", "ssa(sv)a(sa(sv))", &args, deadline)?;
            }
            Err(error) => return Err(error),
        }
        loop {
            remaining(deadline)?;
            if let Ok(stamp) = slice.verify(&self.fs) {
                verified.insert(slice.name.clone(), stamp);
                return Ok(());
            }
            pause(deadline)?;
        }
    }
}

impl HostManager {
    fn discover(deadline: Instant) -> io::Result<Self> {
        let busctl = [
            "/usr/bin/busctl",
            "/run/current-system/sw/bin/busctl",
            "/bin/busctl",
        ]
        .into_iter()
        .map(Path::new)
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        .ok_or_else(|| io::Error::new(ErrorKind::Unsupported, "host busctl not found"))?
        .canonicalize()?;
        let address = match std::env::var("DBUS_SESSION_BUS_ADDRESS") {
            Ok(address) if !address.is_empty() => address,
            Err(std::env::VarError::NotPresent) => {
                let runtime = std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))
                    });
                unix_address(&runtime.join("bus"))?
            }
            _ => return Err(io::Error::other("invalid explicit user bus address")),
        };
        if !address.starts_with("unix:") || address.contains(';') {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "CPU placement requires a single local Unix user bus",
            ));
        }
        let mut manager = Self {
            busctl,
            address,
            destination: DEST.to_owned(),
        };
        let reply = manager.busctl(
            &[
                "call",
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                "s",
                DEST,
            ],
            deadline - REAP,
            deadline,
        )?;
        let owner = bus_string(&reply, "s")?;
        if !owner.starts_with(':') || !owner[1..].bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "invalid user manager bus owner",
            ));
        }
        manager.destination = owner.to_owned();
        Ok(manager)
    }
}

impl Manager for HostManager {
    fn busctl(
        &self,
        args: &[&str],
        deadline: Instant,
        reap_deadline: Instant,
    ) -> io::Result<String> {
        let bus_timeout = format!("--timeout={}us", remaining(deadline)?.as_micros().max(1));
        let mut args = args.to_vec();
        if args.get(1) == Some(&DEST) {
            args[1] = &self.destination;
        }
        let mut command = OwnedCommand::new(&self.busctl);
        command
            .env_clear()
            .env("LC_ALL", "C")
            .current_dir("/")
            .arg(format!("--address={}", self.address))
            .args([
                "--no-pager",
                "--allow-interactive-authorization=no",
                &bus_timeout,
            ])
            .args(&args);
        let output = command.bounded_output(deadline, reap_deadline)?;
        if !output.status.success() {
            return Err(manager_failure(&args, &output.stderr));
        }
        String::from_utf8(output.stdout)
            .map(|s| s.trim().to_owned())
            .map_err(io::Error::other)
    }
}

impl dyn Manager {
    fn call(
        &self,
        method: &str,
        signature: &str,
        params: &[&str],
        end: Instant,
    ) -> io::Result<String> {
        let mut args = vec!["call", DEST, SERVICE, MANAGER, method, signature];
        args.extend_from_slice(params);
        self.busctl(&args, end - REAP, end)
            .map_err(|error| context(error, method))
    }
    fn get(
        &self,
        object: &str,
        interface: &str,
        property: &str,
        end: Instant,
    ) -> io::Result<String> {
        self.busctl(
            &["get-property", DEST, object, interface, property],
            end - REAP,
            end,
        )
    }
}

fn verify_manager_pid(
    proc: &Path,
    core: u32,
    manager_group: &Path,
    reply: &str,
    fdinfo: impl Fn(u32) -> io::Result<String>,
) -> io::Result<()> {
    let pid = reply
        .strip_prefix("u ")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|&pid| pid > 0)
        .ok_or_else(|| io::Error::other("user manager PID unavailable"))?;
    let dir = proc.join(pid.to_string());
    let cmdline = fs::read(dir.join("cmdline"))?;
    let mut args = cmdline.split(|b| *b == 0);
    // Corroborate the relative PID with the manager's actual init.scope.
    if unified(&dir.join("cgroup"))? != manager_group.join("init.scope")
        || fs::read_to_string(dir.join("comm"))?.trim() != "systemd"
        || !args
            .next()
            .is_some_and(|p| p.ends_with(b"/systemd") || p == b"systemd")
        || !args.any(|a| a == b"--user")
    {
        return Err(io::Error::other(
            "cannot identify the local user manager PID",
        ));
    }
    // Unlike /proc/<pid>/ns/pid, pidfd fdinfo is available for a non-dumpable
    // manager. One matching NSpid for both handles proves that the proc mount,
    // caller and manager all number tasks in the same PID namespace.
    if !pidfd_in_proc_namespace(&fdinfo(core)?, core)
        || !pidfd_in_proc_namespace(&fdinfo(pid)?, pid)
    {
        return Err(io::Error::other(
            "cannot confirm core and user manager PID namespaces match",
        ));
    }
    Ok(())
}

fn pidfd_info(proc: &Path, pid: u32) -> io::Result<String> {
    use std::os::fd::AsRawFd;
    let fd = process_guard::pidfd_open(i32::try_from(pid).map_err(io::Error::other)?)?;
    fs::read_to_string(proc.join("self/fdinfo").join(fd.as_raw_fd().to_string()))
}

fn pidfd_in_proc_namespace(info: &str, pid: u32) -> bool {
    ["Pid:", "NSpid:"].into_iter().all(|key| {
        info.lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|value| value.trim().parse::<u32>().ok())
            == Some(pid)
    })
}

fn unsupported(error: io::Error) -> io::Error {
    io::Error::new(ErrorKind::Unsupported, error)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
enum StaleManager {
    Owner,
    Object,
    Method,
    Interface,
    Connection,
}

impl StaleManager {
    const ALL: [Self; 5] = [
        Self::Owner,
        Self::Object,
        Self::Method,
        Self::Interface,
        Self::Connection,
    ];

    fn flag(self) -> u8 {
        1 << self as u8
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{}", .message.escape_debug())]
struct StaleManagerError {
    reason: StaleManager,
    message: String,
}

fn stale_manager(error: &io::Error) -> Option<StaleManager> {
    Some(error.get_ref()?.downcast_ref::<StaleManagerError>()?.reason)
}

fn absent_initial_manager(error: &io::Error) -> bool {
    let diagnostic = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<StaleManagerError>());
    diagnostic.is_some_and(|diagnostic| match diagnostic.reason {
        StaleManager::Connection => {
            diagnostic.message.ends_with(": No such file or directory")
                || diagnostic.message.ends_with(": Connection refused")
        }
        StaleManager::Owner => matches!(
            diagnostic.message.as_str(),
            "Could not get owner of name 'org.freedesktop.systemd1': no such name"
                | "The name org.freedesktop.systemd1 was not provided by any .service files"
        ),
        _ => false,
    })
}

fn manager_failure(args: &[&str], stderr: &[u8]) -> io::Error {
    let stderr = String::from_utf8_lossy(stderr);
    let stderr = stderr.trim();
    let message = match args.first().copied() {
        Some("call") => stderr.strip_prefix("Call failed: "),
        Some("get-property") => args
            .get(3)
            .zip(args.get(4))
            .and_then(|(interface, property)| {
                stderr.strip_prefix(
                    format!("Failed to get property {property} on interface {interface}: ")
                        .as_str(),
                )
            }),
        _ => None,
    }
    .unwrap_or(stderr);
    let stale = if message == "The name is not activatable"
        || message == "The name org.freedesktop.systemd1 was not provided by any .service files"
        || args.get(1).is_some_and(|name| {
            name.starts_with(':')
                && message == format!("The name {name} was not provided by any .service files")
        })
        || message.starts_with("Name \"") && message.ends_with("\" does not exist")
        || (args.get(4) == Some(&"GetNameOwner")
            && message == "Could not get owner of name 'org.freedesktop.systemd1': no such name")
    {
        Some(StaleManager::Owner)
    } else if message.starts_with("Unknown method ") {
        Some(StaleManager::Method)
    } else if message.starts_with("Unknown interface ") {
        Some(StaleManager::Interface)
    } else if message.starts_with("Unknown object ") {
        Some(StaleManager::Object)
    } else if message.starts_with("Failed to connect to ")
        || message == "Connection reset by peer"
        || message == "Transport endpoint is not connected"
    {
        Some(StaleManager::Connection)
    } else {
        None
    };
    if let Some(reason) = stale {
        return io::Error::other(StaleManagerError {
            reason,
            message: message.to_owned(),
        });
    }
    // Only diagnostics verified to mean AccessDenied disable future commands.
    // Unrecognized refusal text is retryable.
    let lookup = args.get(4) == Some(&"GetUnit");
    let kind = if lookup
        && args
            .get(6)
            .is_some_and(|unit| message == format!("Unit {unit} not loaded."))
    {
        ErrorKind::NotFound
    } else if message.ends_with("timed out") || message == "Timeout was reached" {
        ErrorKind::TimedOut
    } else if message == "Access denied" {
        return io::Error::new(ErrorKind::PermissionDenied, BusAccessDenied);
    } else {
        ErrorKind::Other
    };
    io::Error::new(
        kind,
        if message.is_empty() {
            "user manager command failed".to_owned()
        } else {
            message.escape_debug().to_string()
        },
    )
}

#[derive(Debug, thiserror::Error)]
#[error("Access denied")]
struct BusAccessDenied;

fn access_denied(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|e| e.is::<BusAccessDenied>())
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub(crate) struct ManagerCleanupUnconfirmed(LaunchCleanupUnconfirmed);

fn manager_cleanup<T>(result: io::Result<T>, ledger: &SpawnLedger) -> io::Result<T> {
    result.map_err(|error| {
        if unconfirmed(&error) {
            ledger.record_unconfirmed_unmanaged_cleanup();
            // Distinct from a shell guard error: the core ledger already owns this fact.
            io::Error::other(ManagerCleanupUnconfirmed(LaunchCleanupUnconfirmed))
        } else {
            error
        }
    })
}

fn unconfirmed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|e| e.is::<LaunchCleanupUnconfirmed>())
}

fn context(error: io::Error, operation: &str) -> io::Error {
    if unconfirmed(&error) || access_denied(&error) || stale_manager(&error).is_some() {
        error
    } else {
        io::Error::new(error.kind(), format!("{operation}: {error}"))
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| ErrorKind::TimedOut.into())
}

fn pause(deadline: Instant) -> io::Result<()> {
    std::thread::sleep(remaining(deadline)?.min(Duration::from_millis(2)));
    Ok(())
}

fn unix_address(path: &Path) -> io::Result<String> {
    if !path.is_absolute() {
        return Err(io::Error::other("user runtime directory is not absolute"));
    }
    use std::fmt::Write;
    let mut address = "unix:path=".to_owned();
    for &b in path.as_os_str().as_encoded_bytes() {
        if b.is_ascii_alphanumeric() || b"/_.-".contains(&b) {
            address.push(char::from(b));
        } else {
            write!(&mut address, "%{b:02x}").expect("write to string");
        }
    }
    Ok(address)
}

fn bus_string<'a>(reply: &'a str, kind: &str) -> io::Result<&'a str> {
    reply
        .strip_prefix(kind)
        .and_then(|v| v.strip_prefix(" \""))
        .and_then(|v| v.strip_suffix('"'))
        .filter(|v| !v.contains(['"', '\\', '\n', '\0']))
        .ok_or_else(|| io::Error::other("unexpected D-Bus string reply"))
}

fn cgroup_mount(mountinfo: &str) -> io::Result<PathBuf> {
    let mut mounts = mountinfo.lines().filter_map(|line| {
        let (before, after) = line.split_once(" - ")?;
        (after.split_whitespace().next()? == "cgroup2").then_some(before)
    });
    let mount = mounts
        .next()
        .ok_or_else(|| io::Error::other("no cgroup v2 mount"))?;
    let mut fields = mount.split_whitespace().skip(3);
    if mounts.next().is_some() || fields.next() != Some("/") {
        return Err(io::Error::other("cannot map the unified cgroup mount"));
    }
    let path = fields
        .next()
        .filter(|p| !p.contains('\\'))
        .ok_or_else(|| io::Error::other("invalid cgroup mount path"))?;
    cgroup_path(path)
}

fn cgroup_path(path: &str) -> io::Result<PathBuf> {
    let path = Path::new(path);
    if path.is_absolute()
        && path
            .components()
            .skip(1)
            .all(|p| matches!(p, Component::Normal(_)))
    {
        Ok(path.to_owned())
    } else {
        Err(io::Error::other("invalid unified cgroup path"))
    }
}

fn unified(file: &Path) -> io::Result<PathBuf> {
    let text = fs::read_to_string(file)?;
    let mut lines = text.lines();
    let line = lines
        .next()
        .and_then(|line| line.strip_prefix("0::"))
        .filter(|_| lines.next().is_none())
        .ok_or_else(|| io::Error::other("process is not in a unified cgroup hierarchy"))?;
    cgroup_path(line)
}

fn under(mount: &Path, cg: &Path) -> PathBuf {
    mount.join(cg.strip_prefix("/").expect("absolute cgroup path"))
}

fn controllers(dir: &Path) -> io::Result<String> {
    fs::read_to_string(dir.join("cgroup.controllers"))
}

fn limit(raw: &str) -> io::Result<Option<u64>> {
    if raw == "max" {
        Ok(None)
    } else {
        raw.parse::<u64>()
            .ok()
            .filter(|&n| n > 0)
            .map(Some)
            .ok_or_else(|| io::Error::other("invalid cgroup limit"))
    }
}

fn cpu_max(raw: &str) -> io::Result<(Option<u64>, u64)> {
    let mut fields = raw.split_whitespace();
    let quota = fields.next().map(limit).transpose()?;
    let period = fields
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&p| p > 0);
    match (quota, period, fields.next()) {
        (Some(q), Some(p), None) => Ok((q, p)),
        _ => Err(io::Error::other("invalid cpu.max")),
    }
}

fn check_outer(mount: &Path, source: &Path, target: &Path) -> io::Result<()> {
    for cg in source
        .ancestors()
        .take_while(|ancestor| !target.starts_with(ancestor))
    {
        let dir = under(mount, cg);
        let controllers = controllers(&dir)?;
        for (controller, file) in [("cpu", "cpu.max"), ("memory", "memory.max")] {
            let quota = match fs::read_to_string(dir.join(file)) {
                Ok(raw) if controller == "cpu" => cpu_max(&raw)?.0,
                Ok(raw) => limit(raw.trim())?,
                Err(error)
                    if error.kind() == ErrorKind::NotFound
                        && !controllers.split_whitespace().any(|c| c == controller) =>
                {
                    None
                }
                Err(error) => {
                    return Err(context(
                        error,
                        &format!("cannot determine {file} at {}", cg.display()),
                    ));
                }
            };
            if quota.is_some() {
                return Err(io::Error::other(format!(
                    "would leave finite {file} at {}",
                    cg.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
