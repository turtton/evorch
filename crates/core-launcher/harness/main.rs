//! Process-only test harness: no storage/runtime and no GUI. Every failpoint
//! uses a control socket acknowledgement rather than a wall-clock delay.
use core_instance::{ConfigIdentity, Instance, InstanceError, LaunchGuard};
use core_launcher::{CoreBinary, LaunchStage, Launcher};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    sync::Mutex,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use workbench_protocol::{handshake::*, ids::*, wire::InstanceEpoch};

#[cfg(windows)]
use std::fs::File as Channel;
#[cfg(unix)]
use std::os::unix::net::UnixStream as Channel;

struct Control(Mutex<BufReader<Channel>>);
impl Control {
    #[cfg(unix)]
    fn new(config: &ConfigIdentity) -> Self {
        let path = fs::read_to_string(config.config_dir().join("control")).unwrap();
        Self(Mutex::new(BufReader::new(Channel::connect(path).unwrap())))
    }
    /// The control pipe is wiring between the test and this harness, not the product pipe,
    /// so it only refuses remote names and grants the server identification.
    #[cfg(windows)]
    fn new(config: &ConfigIdentity) -> std::io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
        let path = fs::read_to_string(config.config_dir().join("control"))?;
        core_instance::validate_endpoint_path(path.as_ref())?;
        let pipe = Channel::options()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(path)?;
        Ok(Self(Mutex::new(BufReader::new(pipe))))
    }
    fn point(&self, stage: &str, value: u32) {
        let mut io = self.0.lock().unwrap();
        writeln!(
            io.get_mut(),
            "{}",
            serde_json::json!({"stage":stage,"pid":std::process::id(),"value":value})
        )
        .unwrap();
        let mut ack = String::new();
        assert_ne!(
            io.read_line(&mut ack).unwrap(),
            0,
            "controller closed at {stage}"
        );
    }
}
/// The launch and lifetime locks are not behind `value` in this process: it is no file, or
/// another one.
#[cfg(windows)]
fn assert_not_a_lock(config: &ConfigIdentity, value: usize) -> std::io::Result<()> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle, io::RawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_READ_ATTRIBUTES, GetFileInformationByHandle,
    };
    let identity = |handle: RawHandle| {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: only queried; a value that names no file is an error.
        (unsafe { GetFileInformationByHandle(handle, &mut info) } != 0).then_some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    let found = identity(value as RawHandle);
    for name in [".evorch-core.launch", ".evorch-core.lock"] {
        // An open for attributes only is not refused by the locks' exclusion.
        let lock = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .open(config.config_dir().join(name))?;
        let lock = identity(lock.as_raw_handle()).expect("the lock is a file");
        assert_ne!(found, Some(lock), "leaked {name}");
    }
    Ok(())
}
/// Names, on Windows, the step a failure happened in. The error keeps its type, so
/// `AlreadyRunning` still exits 2.
fn stage<T, E: std::fmt::Debug>(name: &str, result: Result<T, E>) -> Result<T, E> {
    #[cfg(windows)]
    if let Err(e) = &result {
        eprintln!("harness {} failed at {name}: {e:?}", std::process::id());
    }
    #[cfg(unix)]
    let _ = name;
    result
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(
            if matches!(
                e.downcast_ref::<InstanceError>(),
                Some(InstanceError::AlreadyRunning)
            ) {
                2
            } else {
                1
            },
        );
    }
}
fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut config = None;
    #[cfg(unix)]
    let mut fd = None;
    #[cfg(windows)]
    let mut handle = None;
    #[cfg(windows)]
    let mut leaked = None;
    let mut client = false;
    let mut scan = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config-dir" => config = args.next().map(PathBuf::from),
            #[cfg(unix)]
            "--launch-fd" => fd = Some(args.next().unwrap().parse::<i32>()?),
            #[cfg(windows)]
            "--launch-handle" => handle = Some(args.next().unwrap().parse::<usize>()?),
            #[cfg(windows)]
            "--leaked-handle" => leaked = Some(args.next().unwrap().parse::<usize>()?),
            "--client" => client = true,
            "--scan" => scan = true,
            _ => panic!("bad arg {a}"),
        }
    }
    let config = stage("config", ConfigIdentity::new(&config.unwrap()))?;
    #[cfg(unix)]
    if let Ok(mode) = fs::read_to_string(config.config_dir().join("uncontrolled")) {
        return uncontrolled_core(&config, fd, &mode);
    }
    #[cfg(unix)]
    if config.config_dir().join("ignore-sigterm").exists() {
        // Installed before the first control point, so a controller that has
        // seen the process report in knows SIGTERM can no longer end it.
        // SAFETY: SIG_IGN is async-signal-safe and no other thread exists yet.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    #[cfg(unix)]
    let control = Control::new(&config);
    #[cfg(windows)]
    let control = std::sync::Arc::new(stage("control", Control::new(&config))?);
    if scan {
        // This is an actually exec'd process, not merely an fcntl assertion.
        #[cfg(unix)]
        for entry in fs::read_dir("/proc/self/fd")? {
            let Ok(path) = fs::read_link(entry?.path()) else {
                continue;
            };
            assert!(
                !path
                    .file_name()
                    .is_some_and(|n| n == ".evorch-core.launch" || n == ".evorch-core.lock"),
                "leaked {path:?}"
            );
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, GetFileType};
            // stdin is still the NUL the core was given.
            // SAFETY: stdin is live.
            let kind = unsafe { GetFileType(std::io::stdin().as_raw_handle()) };
            assert_eq!(kind, FILE_TYPE_CHAR);
            // The core's launch handle must not have followed into this process.
            if let Some(value) = leaked {
                assert_not_a_lock(&config, value)?;
                control.point("no-leak", 1);
            }
        }
        control.point("scan-clean", 0);
        return Ok(());
    }
    let runtime = PathBuf::from(fs::read_to_string(config.config_dir().join("runtime"))?);
    if client {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let socket = config.socket(&runtime)?;
        let binary = stage("binary", CoreBinary::explicit(&std::env::current_exe()?))?;
        let cc = workbench_client::ClientConfig::new(
            ClientId::new(format!("c-{}", std::process::id()))?,
            BuildInfo {
                name: "harness".into(),
                version: "1".into(),
                revision: None,
            },
        );
        let launcher = stage("connect", Launcher::with_socket(config, binary, cc, socket))?;
        // `MAX` is no deadline (tokio treats an overflowing one as far future); the test
        // ends the wait.
        let launcher = launcher.diagnostic_after(std::time::Duration::MAX);
        control.point("client-start", 0);
        let connected = rt.block_on(launcher.connect_or_start_observed(|s| match s {
            LaunchStage::BeforeSpawn => control.point("before-spawn", 0),
            LaunchStage::Spawned(pid) => control.point("spawned", pid),
            LaunchStage::WaitingForLaunch => control.point("waiting-launch", 0),
            LaunchStage::LifetimeBusy => control.point("lifetime-busy", 0),
            LaunchStage::AlreadyRunning => control.point("already-running", 0),
            // The harness core never holds a handshake for a client it spawned.
            LaunchStage::CoreStarting(_) => control.point("core-starting", 0),
        }));
        let connected = stage("connect", connected)?;
        control.point(
            "connected",
            connected.server_hello().instance_epoch.0 as u32,
        );
        return Ok(());
    }
    control.point("inherited", 0);
    #[cfg(unix)]
    let launch = match fd {
        // SAFETY: owned inherited launch fd, at entry before runtime creation.
        Some(fd) => unsafe { LaunchGuard::adopt(&config, fd)? },
        None => LaunchGuard::acquire(&config)?,
    };
    #[cfg(unix)]
    let adopted = 0;
    #[cfg(windows)]
    let (launch, adopted) = match handle {
        // SAFETY: the launcher's handle, at entry before the runtime exists.
        Some(value) => match unsafe { LaunchGuard::adopt(&config, value as _) } {
            Ok(launch) => (launch, 1),
            Err(error) => {
                control.point("adopt-failed", 0);
                return Err(error.into());
            }
        },
        None => (stage("launch-lock", LaunchGuard::acquire(&config))?, 0),
    };
    control.point("adopted", adopted);
    if config.config_dir().join("fail-before-ready").exists() {
        return Err("injected startup failure".into());
    }
    let instance = stage("lifetime", Instance::acquire(&launch, &runtime))?;
    let mut scan = std::process::Command::new(std::env::current_exe()?);
    scan.arg("--scan")
        .arg("--config-dir")
        .arg(config.config_dir());
    #[cfg(windows)]
    if let Some(value) = handle {
        scan.arg("--leaked-handle").arg(value.to_string());
    }
    assert!(scan.status()?.success());
    control.point("before-ready", 0);
    #[cfg(unix)]
    let listener = instance.bind()?;
    #[cfg(unix)]
    listener.set_nonblocking(true)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        #[cfg(unix)]
        let listener = tokio::net::UnixListener::from_std(listener)?;
        // A named pipe is created inside the runtime that serves it.
        #[cfg(windows)]
        let mut listener = stage("bind", instance.bind())?;
        let epoch = (uuid::Uuid::new_v4().as_u128() as u64).max(1);
        let mut hello = server_hello(&config, epoch)?;
        if let Ok(data) = fs::read(config.config_dir().join("hello.json")) {
            let mut value = serde_json::to_value(&hello)?;
            let overrides: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&data)?;
            value.as_object_mut().unwrap().extend(overrides);
            hello = serde_json::from_value(value)?;
        }
        stage("publish", instance.publish(epoch))?;
        control.point("ready", 0);
        drop(launch);
        loop {
            #[cfg(unix)]
            let (mut socket, _) = listener.accept().await?;
            #[cfg(windows)]
            let mut socket = stage("accept", listener.accept().await)?;
            // Lets the test see when every client handle is released.
            #[cfg(windows)]
            control.point("accepted", 0);
            if config.config_dir().join("disconnect-before-hello").exists() {
                // The old owner stays alive after closing just this transport.
                // The controller releases lifetime only after the new client
                // has observed it busy, reproducing an idle-exit race.
                let len = socket.read_u32().await?;
                assert!(len <= 1024 * 1024);
                let mut bytes = vec![0; len as usize];
                socket.read_exact(&mut bytes).await?;
                let _: ClientHello = serde_json::from_slice(&bytes)?;
                control.point("before-hello", 0);
                drop(listener);
                drop(socket);
                control.point("hello-disconnected", 0);
                return Ok(());
            }
            if config.config_dir().join("exit-after-first-hello").exists() {
                // A clean exit such as idle exit: answer once, then drop the
                // listener and `Instance` (which removes the socket) and return.
                let len = socket.read_u32().await?;
                let mut bytes = vec![0; len as usize];
                socket.read_exact(&mut bytes).await?;
                let reply = workbench_protocol::framing::encode_frame(
                    &HandshakeReply::Accepted(hello),
                    1024 * 1024,
                )?;
                socket.write_all(&reply).await?;
                socket.flush().await?;
                return Ok(());
            }
            let hello = hello.clone();
            let refuse = config.config_dir().join("reject-hello").exists();
            #[cfg(windows)]
            let control = control.clone();
            tokio::spawn(async move {
                let len = socket.read_u32().await.unwrap();
                assert!(len <= 1024 * 1024);
                let mut bytes = vec![0; len as usize];
                socket.read_exact(&mut bytes).await.unwrap();
                let _: ClientHello = serde_json::from_slice(&bytes).unwrap();
                let reply = if refuse {
                    HandshakeReply::Rejected(HandshakeRejected {
                        reason: RejectReason::UnsupportedVersion,
                        message: "harness refuses every version".into(),
                        supported_versions: vec![ProtocolVersion::CURRENT],
                        missing_capabilities: vec![],
                        recommended_action: RecommendedAction::UpgradeClient,
                    })
                } else {
                    HandshakeReply::Accepted(hello)
                };
                let reply = workbench_protocol::framing::encode_frame(&reply, 1024 * 1024).unwrap();
                socket.write_all(&reply).await.unwrap();
                let mut buf = [0; 4096];
                while socket.read(&mut buf).await.unwrap_or(0) != 0 {}
                #[cfg(windows)]
                {
                    drop(socket);
                    control.point("closed", 0);
                }
            });
        }
        #[allow(unreachable_code)]
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}

fn server_hello(
    config: &ConfigIdentity,
    epoch: u64,
) -> Result<ServerHello, Box<dyn std::error::Error>> {
    Ok(ServerHello {
        protocol_version: ProtocolVersion::CURRENT,
        capabilities: Capability::IMPLEMENTED.to_vec(),
        server_build: BuildInfo {
            name: "harness".into(),
            version: "1".into(),
            revision: None,
        },
        core: CoreIdentity::new(config.identity())?,
        instance_epoch: InstanceEpoch(epoch),
        limits: WireLimits::default(),
        status: CoreStatus {
            tool_sandbox: workbench_protocol::handshake::ToolSandbox::Unavailable,
            state: CoreState::Ready,
            retention_reasons: vec![],
            running: ActivityCounts::default(),
        },
    })
}

/// A core a test drives without control points, serving one connection:
/// `die-while-starting` announces that it starts and then exits as a crash,
/// anything else accepts the connection and exits once it closes.
#[cfg(unix)]
fn uncontrolled_core(
    config: &ConfigIdentity,
    fd: Option<i32>,
    mode: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: owned inherited launch fd, at entry before runtime creation.
    let launch = unsafe { LaunchGuard::adopt(config, fd.expect("spawned by a launcher"))? };
    let runtime = PathBuf::from(fs::read_to_string(config.config_dir().join("runtime"))?);
    let instance = Instance::acquire(&launch, &runtime)?;
    let listener = instance.bind()?;
    let epoch = 1;
    instance.publish(epoch)?;
    drop(launch);
    let (mut socket, _) = listener.accept()?;
    let mut length = [0; 4];
    std::io::Read::read_exact(&mut socket, &mut length)?;
    let mut hello = vec![0; u32::from_be_bytes(length) as usize];
    std::io::Read::read_exact(&mut socket, &mut hello)?;
    let die = mode == "die-while-starting";
    let reply = if die {
        HandshakeReply::Starting(StartupStep::PreparingRecovery)
    } else {
        HandshakeReply::Accepted(server_hello(config, epoch)?)
    };
    socket.write_all(&workbench_protocol::framing::encode_frame(
        &reply,
        1024 * 1024,
    )?)?;
    if die {
        std::process::exit(1);
    }
    let mut rest = [0; 4096];
    while std::io::Read::read(&mut socket, &mut rest)? != 0 {}
    Ok(())
}
