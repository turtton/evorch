//! The planned-restart exec boundary of `core_instance::handoff` on aarch64-darwin (ADR 0054
//! step 5, "Tests": exec boundary): the real `prepare_exec_handoff`, `raw_exec`, entry parsing,
//! `HandoffEntry::inspect` and `adopt_handoff`, and the successor's refusals.
//!
//! Every role must start single-threaded, which a libtest test never is, so the test runs this
//! binary again with `EVORCH_HANDOFF_ROLE` set and a Mach-O constructor runs the role before
//! libtest exists (as in `darwin_primitives.rs`). The test waits for the child's end of file and
//! exit status; nextest bounds a hang.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use core_instance::{
    ConfigIdentity, HANDOFF_FORMAT_VERSION, Instance, LaunchGuard,
    handoff::{
        BlockedShutdownSignals, HandoffRecord,
        boot::BootDeadline,
        entry::{BootMode, EntryOptions},
        receipt::ProcessStart,
    },
    platform::darwin::{lock, ticket},
    running_build_identity,
};
use std::{
    ffi::OsString,
    fs::{File, OpenOptions},
    io::ErrorKind,
    os::{
        fd::{AsRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const ROLE: &str = "EVORCH_HANDOFF_ROLE";
const CONFIG: &str = "EVORCH_HANDOFF_CONFIG";
const IPC: &str = "/tmp";

#[used]
#[unsafe(link_section = "__DATA,__mod_init_func")]
static ROLE_ENTRY: extern "C" fn() = role_entry;

extern "C" fn role_entry() {
    let Some(role) = std::env::var_os(ROLE) else {
        return;
    };
    let result = std::panic::catch_unwind(|| run_role(&role.to_string_lossy()));
    let code = match result {
        Ok(Ok(())) => 0,
        Ok(Err(message)) => {
            eprintln!("role {}: {message}", role.to_string_lossy());
            1
        }
        Err(_) => 101,
    };
    // SAFETY: ends the role process without running libtest or any destructor.
    unsafe { libc::_exit(code) }
}

type RoleResult = Result<(), String>;

fn ensure(condition: bool, message: impl Into<String>) -> RoleResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn io<T>(result: std::io::Result<T>, what: &str) -> Result<T, String> {
    result.map_err(|error| format!("{what}: {error}"))
}

fn run_role(role: &str) -> RoleResult {
    match role {
        "predecessor" => predecessor(),
        "successor" => successor(),
        "inspect" => inspect_only(),
        other => Err(format!("unknown role {other}")),
    }
}

fn config() -> Result<ConfigIdentity, String> {
    let dir = std::env::var_os(CONFIG).ok_or("no config directory")?;
    io(ConfigIdentity::new(Path::new(&dir)), "config")
}

fn record(config: &ConfigIdentity, build: String) -> Result<HandoffRecord, String> {
    Ok(HandoffRecord {
        restart_id: "restart".into(),
        config_identity: config.identity().into(),
        predecessor_epoch: 1,
        successor_epoch: 2,
        nonce_hash: "nonce".into(),
        successor_build: build,
        boot_deadline: io(BootDeadline::start(), "deadline")?,
    })
}

fn pending(signal: libc::c_int) -> bool {
    // SAFETY: reads the calling (only) thread's pending set.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    unsafe { libc::sigpending(&mut set) };
    unsafe { libc::sigismember(&set, signal) == 1 }
}

fn cloexec(fd: RawFd) -> bool {
    // SAFETY: only reads the descriptor flags.
    unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
}

// ---------------------------------------------------------------- the exec

fn predecessor() -> RoleResult {
    let signals = io(BlockedShutdownSignals::at_entry(), "block at entry")?;
    let build = io(running_build_identity(), "build")?;
    let config = config()?;
    let launch = LaunchGuard::acquire(&config).map_err(|e| format!("launch: {e}"))?;
    let instance =
        Instance::acquire(&launch, Path::new(IPC)).map_err(|e| format!("instance: {e}"))?;
    drop(launch);

    // A stray descriptor without FD_CLOEXEC and a pipe made without atomic CLOEXEC.
    let stray = io(File::open("/dev/null"), "stray")?.into_raw_fd();
    // SAFETY: clears FD_CLOEXEC on the stray descriptor this role owns.
    ensure(
        unsafe { libc::fcntl(stray, libc::F_SETFD, 0) } == 0,
        "clear stray",
    )?;
    let mut plain = [-1; 2];
    // SAFETY: a plain pipe, deliberately without CLOEXEC.
    ensure(unsafe { libc::pipe(plain.as_mut_ptr()) } == 0, "plain pipe")?;

    let exe = io(std::env::current_exe(), "current exe")?;
    let stale = instance
        .prepare_exec_handoff(
            &signals,
            &exe,
            &["--launch-fd".into(), "9".into()],
            record(&config, build.clone())?,
        )
        .err()
        .ok_or("a stale --launch-fd argument was accepted")?;
    ensure(
        stale.kind() == ErrorKind::InvalidInput,
        format!("stale argument: {stale}"),
    )?;

    // A failed exec (missing target) restores the flags it cleared and leaves the process as
    // it was.
    let missing = exe.with_file_name("missing-successor");
    let prepared = io(
        instance.prepare_exec_handoff(&signals, &missing, &[], record(&config, build.clone())?),
        "prepare the missing target",
    )?;
    // SAFETY: single-threaded role; nothing else forks or closes descriptors.
    let error = unsafe { prepared.raw_exec() }
        .err()
        .ok_or("the missing target was executed")?;
    ensure(
        error.kind() == ErrorKind::NotFound,
        format!("missing target: {error}"),
    )?;
    ensure(
        !cloexec(stray) && !cloexec(plain[0]),
        "a failed exec changed the flags of unrelated descriptors",
    )?;

    // A shutdown signal sent while blocked before the exec survives it.
    // SAFETY: sends a signal this process blocks to itself.
    ensure(
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) } == 0,
        "kill",
    )?;
    let start = io(ProcessStart::current(), "process start")?;
    // SAFETY: single-threaded role; the environment is read by `prepare_exec_handoff` below.
    unsafe {
        std::env::set_var(ROLE, "successor");
        std::env::set_var(
            "EVORCH_HANDOFF_START",
            serde_json::to_string(&start).unwrap(),
        );
        std::env::set_var(
            "EVORCH_HANDOFF_STRAY",
            format!("{stray},{},{}", plain[0], plain[1]),
        );
    }
    let prepared = io(
        instance.prepare_exec_handoff(&signals, &exe, &["--keep".into()], record(&config, build)?),
        "prepare",
    )?;
    // SAFETY: as above.
    let error = unsafe { prepared.raw_exec() }
        .err()
        .ok_or("exec returned Ok")?;
    Err(format!("exec failed: {error}"))
}

fn successor() -> RoleResult {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let entry = io(EntryOptions::parse(args), "entry options")?;
    ensure(
        entry.args == ["--keep"],
        format!("arguments {:?}", entry.args),
    )?;
    let BootMode::PlannedHandoff(handoff) = entry.mode else {
        return Err("the successor entry is not a planned handoff".into());
    };
    // SAFETY: single-threaded entry; the descriptors were passed by the predecessor.
    let entry = io(unsafe { handoff.inspect() }, "inspect")?;
    ensure(
        pending(libc::SIGTERM),
        "the SIGTERM sent before the exec is lost",
    )?;
    let start: ProcessStart =
        serde_json::from_str(&std::env::var("EVORCH_HANDOFF_START").map_err(|_| "no start")?)
            .map_err(|e| e.to_string())?;
    ensure(
        io(ProcessStart::current(), "process start")? == start,
        "the exec changed the process start",
    )?;
    let config = config()?;
    // Another description is refused while the inherited one holds the lock across the exec.
    let other = io(
        File::open(config.config_dir().join(".evorch-core.lock")),
        "open the lock again",
    )?;
    let refused = lock::hold_exclusive(&other).expect_err("a second description took the lock");
    ensure(
        refused.kind() == ErrorKind::WouldBlock,
        format!("second description: {refused}"),
    )?;
    let (instance, proof) = io(
        Instance::adopt_handoff(&config, Path::new(IPC), entry),
        "adopt",
    )?;
    ensure(
        proof.successor_epoch() == 2 && proof.restart_id() == "restart",
        "proof",
    )?;
    ensure(instance.identity == config.identity(), "identity")?;
    println!("successor ok");
    Ok(())
}

#[test]
fn a_prepared_exec_hands_the_lock_and_a_pending_sigterm_to_a_successor_that_adopts() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .env(ROLE, "predecessor")
        .env(CONFIG, dir.path().join("config"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr:\n{stderr}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "successor ok\n");
}

// ---------------------------------------------------------------- the successor's refusals

/// Inspects descriptors 3 and 4 as the lifetime lock and the ticket and, when that passes,
/// adopts; prints the first refusal. With `EVORCH_TICKET_VARIANT` the role first writes its own
/// ticket for the lock at 3, since only it knows its pid; the pipe's read end becomes 4.
fn inspect_only() -> RoleResult {
    // As the exec would have set it for a successor.
    io(BlockedShutdownSignals::at_entry(), "block at entry")?;
    if let Ok(variant) = std::env::var("EVORCH_TICKET_VARIANT") {
        let config = config()?;
        // SAFETY: fstat writes a local stat of the inherited descriptor 3.
        let mut meta: libc::stat = unsafe { std::mem::zeroed() };
        ensure(unsafe { libc::fstat(3, &mut meta) } == 0, "fstat")?;
        let (mut pid, mut device, mut inode) =
            (std::process::id(), meta.st_dev as u64, meta.st_ino);
        // The parent's build: pinning the image here would open a descriptor before the ticket.
        let mut build = std::env::var("EVORCH_TICKET_BUILD").map_err(|_| "no build")?;
        match variant.as_str() {
            "pid" => pid += 1,
            "device" => device += 1,
            "inode" => inode += 1,
            "build" => build = format!("sha256:{}", "0".repeat(64)),
            "valid" => {}
            other => return Err(format!("unknown variant {other}")),
        }
        let data = serde_json::to_vec(&serde_json::json!({
            "version": HANDOFF_FORMAT_VERSION,
            "pid": pid,
            "device": device,
            "inode": inode,
            "record": record(&config, build)?,
        }))
        .map_err(|e| e.to_string())?;
        let read = io(ticket::write(&data), "ticket")?;
        ensure(
            read.as_raw_fd() == 4,
            format!("ticket at {}", read.as_raw_fd()),
        )?;
        std::mem::forget(read);
    }
    // SAFETY: single-threaded entry; the test passed exactly these descriptors.
    let entry = match unsafe { core_instance::handoff::HandoffEntry::inspect(3, 4) } {
        Ok(entry) => entry,
        Err(error) => {
            println!("inspect: {error}");
            return Ok(());
        }
    };
    let _ = io(core_instance::platform::darwin::image::running(), "pin")?;
    match Instance::adopt_handoff(&config()?, Path::new(IPC), entry) {
        Ok(_) => println!("adopted"),
        Err(error) => println!("adopt: {error}"),
    }
    Ok(())
}

struct Fixture {
    _dir: tempfile::TempDir,
    config_dir: PathBuf,
    lifetime: File,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join("config");
        ConfigIdentity::new(&config_dir).unwrap();
        let lifetime = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(config_dir.join(".evorch-core.lock"))
            .unwrap();
        lock::hold_exclusive(&lifetime).unwrap();
        Self {
            _dir: dir,
            config_dir,
            lifetime,
        }
    }

    /// Runs the `inspect` role with `fds` as descriptors 3, 4, ... and returns what it printed.
    fn inspect(&self, fds: &[RawFd], variant: Option<&str>) -> String {
        let fds = fds.to_vec();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .env(ROLE, "inspect")
            .env(CONFIG, &self.config_dir)
            .stdin(Stdio::null());
        if let Some(variant) = variant {
            command
                .env("EVORCH_TICKET_VARIANT", variant)
                .env("EVORCH_TICKET_BUILD", running_build_identity().unwrap());
        }
        // SAFETY: dup2, fcntl and getdtablesize are async-signal-safe; the sources stay open in
        // the parent until the child has exited. A source already at its target only loses
        // FD_CLOEXEC. Descriptors the test process inherited without FD_CLOEXEC (a CI runner
        // leaves some) must not reach the role, which checks its exact descriptor set.
        unsafe {
            command.pre_exec(move || {
                let first_free = 3 + fds.len() as RawFd;
                for fd in 3..libc::getdtablesize() {
                    if fd >= first_free || !fds.contains(&fd) {
                        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    }
                }
                for (index, &fd) in fds.iter().enumerate() {
                    let target = 3 + index as RawFd;
                    if fd == target {
                        if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    } else if libc::dup2(fd, target) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_eq!(
            output.status.code(),
            Some(0),
            "stdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        stdout
    }
}

#[test]
fn the_successor_refuses_unexpected_descriptors_and_a_ticket_that_is_not_a_closed_pipe() {
    let fixture = Fixture::new();
    let lifetime = fixture.lifetime.as_raw_fd();

    // An extra descriptor beside the lock and the ticket.
    let ticket = ticket::write(b"{}").unwrap();
    let extra = File::open("/dev/null").unwrap();
    let printed = fixture.inspect(&[lifetime, ticket.as_raw_fd(), extra.as_raw_fd()], None);
    assert_eq!(printed, "inspect: unexpected inherited descriptors\n");

    // A regular file holding data as the ticket.
    let mut regular = tempfile::tempfile().unwrap();
    std::io::Write::write_all(&mut regular, b"{}").unwrap();
    std::io::Seek::rewind(&mut regular).unwrap();
    let printed = fixture.inspect(&[lifetime, regular.as_raw_fd()], None);
    assert_eq!(printed, "inspect: the handoff ticket is not a pipe\n");

    // A FIFO whose writer stays open is refused at once, without waiting for it.
    let mut fds = [-1; 2];
    // SAFETY: a new pipe owned by this test.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let (read, write) = unsafe {
        use std::os::fd::FromRawFd;
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    let printed = fixture.inspect(&[lifetime, read.as_raw_fd()], None);
    assert!(
        printed.starts_with("inspect: ") && !printed.contains("descriptors"),
        "{printed}"
    );
    drop((read, write));

    // A ticket longer than the limit cannot even be written.
    assert!(ticket::write(&vec![b' '; ticket::TICKET_LIMIT + 1]).is_err());
}

#[test]
fn the_successor_refuses_a_ticket_for_another_process_lock_or_build() {
    let fixture = Fixture::new();
    let lifetime = fixture.lifetime.as_raw_fd();
    assert_eq!(fixture.inspect(&[lifetime], Some("valid")), "adopted\n");
    for variant in ["pid", "device", "inode"] {
        assert_eq!(
            fixture.inspect(&[lifetime], Some(variant)),
            "inspect: unsafe core IPC path\n",
            "{variant}"
        );
    }
    assert_eq!(
        fixture.inspect(&[lifetime], Some("build")),
        "adopt: unsafe core IPC path\n"
    );
}

#[test]
fn a_restart_receipt_is_written_through_the_verified_directory_and_read_back() {
    use core_instance::handoff::{boot::BootFailure, receipt::RestartBootReceipt};
    let dir = tempfile::tempdir().unwrap();
    let config = ConfigIdentity::new(&dir.path().join("config")).unwrap();
    assert_eq!(config.read_restart_receipt().unwrap(), None);
    let mut receipt = RestartBootReceipt::restarting(&config, "restart".into(), 1, 2).unwrap();
    config.write_restart_receipt(&receipt).unwrap();
    assert_eq!(
        config.read_restart_receipt().unwrap().as_ref(),
        Some(&receipt)
    );
    receipt.failed(BootFailure::Terminate, None).unwrap();
    config.write_restart_receipt(&receipt).unwrap();
    assert_eq!(config.read_restart_receipt().unwrap(), Some(receipt));
    let mode = std::fs::metadata(config.restart_receipt_path()).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o7777,
        0o600
    );
}
