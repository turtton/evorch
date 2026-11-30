use super::ProjectLimit;
use crate::owned::OwnedCommand;
use process_guard::{LaunchCleanupUnconfirmed, ReadyHelper};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fmt, fs,
    io::{self, ErrorKind},
    num::NonZeroU32,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, TryLockError},
    time::{Duration, Instant},
};

const PREPARE: Duration = Duration::from_secs(2);
const PLACEMENT: Duration = Duration::from_millis(500);
const REAP: Duration = Duration::from_millis(100);
const PERIOD: u64 = 100_000;
const DEST: &str = "org.freedesktop.systemd1";
const SERVICE: &str = "/org/freedesktop/systemd1";
const MANAGER: &str = "org.freedesktop.systemd1.Manager";
const UNIT: &str = "org.freedesktop.systemd1.Unit";
const SLICE: &str = "org.freedesktop.systemd1.Slice";

pub(super) struct Budget {
    name: String,
    cores: NonZeroU32,
    project_limit: Arc<ProjectLimit>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    capability: Option<Result<Backend, ()>>,
    projects: HashMap<PathBuf, NonZeroU32>,
    verified: HashMap<String, Stamp>,
    warned: HashSet<String>,
}

#[derive(Clone, Debug)]
struct Backend {
    manager: Arc<dyn Manager>,
    fs: PathBuf,
    app: PathBuf,
}

trait Manager: fmt::Debug + Send + Sync {
    fn busctl(&self, args: &[&str], deadline: Instant) -> io::Result<String>;
}

#[derive(Debug)]
struct HostManager {
    busctl: PathBuf,
    address: String,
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
    parent: Slice,
    project: Option<Slice>,
}

impl Budget {
    pub(super) fn new(identity: &str, cores: NonZeroU32, project_limit: Arc<ProjectLimit>) -> Self {
        // The identity comes from ConfigIdentity, not a project or a tool argument.
        assert!(identity.len() == 64 && identity.bytes().all(|b| b.is_ascii_hexdigit()));
        Self {
            name: format!("app-evorch{identity}"),
            cores,
            project_limit,
            state: Mutex::default(),
        }
    }

    pub(super) fn prepare(&self, root: Option<&Path>) -> io::Result<Option<Placement>> {
        let deadline = Instant::now() + PREPARE;
        let mut state = loop {
            match self.state.try_lock() {
                Ok(state) => break state,
                Err(TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    if let Err(error) = pause(deadline) {
                        tracing::warn!(%error, cores = %self.cores, "sandbox shell CPU quota preparation unavailable");
                        return Ok(None);
                    }
                }
            }
        };
        let desired_project = root.map(|root| {
            let cores = *state.projects.entry(root.to_owned()).or_insert_with(|| {
                (self.project_limit)(root)
                    .unwrap_or(self.cores)
                    .min(self.cores)
            });
            (root, cores)
        });
        if state.capability.is_none() {
            state.capability = match Backend::discover(deadline) {
                Ok(backend) => Some(Ok(backend)),
                Err(error) if unconfirmed(&error) => return Err(error),
                Err(error) => {
                    tracing::warn!(%error, cores = %self.cores, "sandbox shell CPU quota unavailable");
                    if error.kind() == ErrorKind::TimedOut {
                        None
                    } else {
                        Some(Err(()))
                    }
                }
            };
        }
        let Some(Ok(backend)) = state.capability.clone() else {
            return Ok(None);
        };
        let parent = Slice::new(&self.name, &backend.app, self.cores);
        if let Err(error) = backend.ensure_slice(&parent, &mut state.verified, deadline) {
            if unconfirmed(&error) {
                return Err(error);
            }
            if state.warned.insert(parent.name.clone()) {
                tracing::warn!(%error, cores = %self.cores, "sandbox shell CPU quota parent could not be verified");
            }
            return Ok(None);
        }
        let project = if let Some((root, cores)) = desired_project {
            if cores < self.cores {
                let id = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
                let leaf = Slice::new(&format!("{}-p{id}", self.name), &parent.cg, cores);
                match backend.ensure_slice(&leaf, &mut state.verified, deadline) {
                    Ok(()) => Some(leaf),
                    Err(error) if unconfirmed(&error) => return Err(error),
                    Err(error) => {
                        if state.warned.insert(leaf.name) {
                            tracing::warn!(%error, project = %root.display(), %cores,
                                "sandbox project CPU quota unavailable; using common parent only");
                        }
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };
        if Instant::now() >= deadline || !parent.matches(&backend.fs) {
            return Ok(None);
        }
        Ok(Some(Placement {
            backend,
            parent,
            project,
        }))
    }
}

impl Placement {
    pub(crate) fn place(
        &self,
        helper: ReadyHelper<'_>,
        ready: Instant,
        h: Instant,
    ) -> io::Result<()> {
        let pid = helper.live_pid()?;
        let end = (ready + PLACEMENT).min(h - PLACEMENT);
        let result = self.attach(pid, end - REAP, end);
        match result {
            Ok(()) => tracing::debug!(
                elapsed_ms = ready.elapsed().as_secs_f64() * 1000.0,
                "sandbox shell CPU placement confirmed"
            ),
            Err(error) if unconfirmed(&error) => return Err(error),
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
            cli_deadline,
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
    fn discover(deadline: Instant) -> io::Result<Self> {
        let fs = cgroup_mount(&fs::read_to_string("/proc/self/mountinfo")?)?;
        let manager: Arc<dyn Manager> = Arc::new(HostManager::discover()?);
        let path = manager
            .get(SERVICE, MANAGER, "ControlGroup", deadline - REAP)
            .map_err(|error| context(error, "cannot read user manager ControlGroup"))?;
        let cg = cgroup_path(bus_string(&path, "s")?)?;
        let app = cg.join("app.slice");
        let source = unified(Path::new("/proc/self/cgroup"))?;
        check_outer(&fs, &source, &app)?;
        if !controllers(&under(&fs, &app))?
            .split_whitespace()
            .any(|c| c == "cpu")
        {
            return Err(io::Error::other(
                "CPU controller is not delegated to app.slice",
            ));
        }
        Ok(Self { manager, fs, app })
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
        let cli_deadline = deadline - REAP;
        let properties = [
            "CPUQuotaPerSecUSec",
            "t",
            &quota,
            "CPUQuotaPeriodUSec",
            "t",
            &period,
        ];
        match self
            .manager
            .call("GetUnit", "s", &[&slice.name], cli_deadline)
        {
            Ok(reply) => {
                let object = bus_string(&reply, "o")?;
                if !object.starts_with("/org/freedesktop/systemd1/unit/")
                    || !object
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"/_".contains(&b))
                {
                    return Err(io::Error::other("invalid systemd unit object path"));
                }
                let transient = self.manager.get(object, UNIT, "Transient", cli_deadline)?;
                let description = self
                    .manager
                    .get(object, UNIT, "Description", cli_deadline)?;
                let group = self
                    .manager
                    .get(object, SLICE, "ControlGroup", cli_deadline)?;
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
                        .call("SetUnitProperties", "sba(sv)", &args, cli_deadline)?;
                }
            }
            Err(error) if unconfirmed(&error) || error.kind() == ErrorKind::TimedOut => {
                return Err(error);
            }
            Err(_) => {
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
                self.manager.call(
                    "StartTransientUnit",
                    "ssa(sv)a(sa(sv))",
                    &args,
                    cli_deadline,
                )?;
            }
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
    fn discover() -> io::Result<Self> {
        let busctl = [
            "/usr/bin/busctl",
            "/run/current-system/sw/bin/busctl",
            "/bin/busctl",
        ]
        .into_iter()
        .map(Path::new)
        .find(|p| fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "host busctl not found"))?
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
        Ok(Self { busctl, address })
    }
}

impl Manager for HostManager {
    fn busctl(&self, args: &[&str], deadline: Instant) -> io::Result<String> {
        let bus_timeout = format!("--timeout={}us", remaining(deadline)?.as_micros().max(1));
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
            .args(args);
        String::from_utf8(command.bounded_output(deadline)?)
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
        self.busctl(&args, end)
            .map_err(|error| context(error, method))
    }
    fn get(
        &self,
        object: &str,
        interface: &str,
        property: &str,
        end: Instant,
    ) -> io::Result<String> {
        self.busctl(&["get-property", DEST, object, interface, property], end)
    }
}

fn unconfirmed(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|e| e.is::<LaunchCleanupUnconfirmed>())
}

fn context(error: io::Error, operation: &str) -> io::Error {
    if unconfirmed(&error) {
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
