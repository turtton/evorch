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
    fn new(config: &ConfigIdentity) -> Self {
        let path = fs::read_to_string(config.config_dir().join("control")).unwrap();
        #[cfg(unix)]
        let stream = Channel::connect(path).unwrap();
        #[cfg(windows)]
        let stream = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
            core_instance::validate_endpoint_path(path.as_ref()).unwrap();
            let pipe = Channel::options()
                .read(true)
                .write(true)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(path)
                .unwrap();
            windows_security::verify_owner(&pipe).unwrap();
            pipe
        };
        Self(Mutex::new(BufReader::new(stream)))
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
    let mut fd = None;
    let mut client = false;
    let mut scan = false;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--config-dir" => config = args.next().map(PathBuf::from),
            "--launch-fd" => fd = Some(args.next().unwrap().parse::<i32>()?),
            "--client" => client = true,
            "--scan" => scan = true,
            _ => panic!("bad arg {a}"),
        }
    }
    let config = ConfigIdentity::new(&config.unwrap())?;
    #[cfg(unix)]
    if config.config_dir().join("ignore-sigterm").exists() {
        // Installed before the first control point, so a controller that has
        // seen the process report in knows SIGTERM can no longer end it.
        // SAFETY: SIG_IGN is async-signal-safe and no other thread exists yet.
        unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
    }
    let control = Control::new(&config);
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
            // SAFETY: stdin is live. The inherited launch lock was replaced
            // with NUL at adoption and must not reach this grandchild.
            let kind = unsafe { GetFileType(std::io::stdin().as_raw_handle()) };
            assert_eq!(kind, FILE_TYPE_CHAR);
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
        let binary = CoreBinary::explicit(&std::env::current_exe()?)?;
        let cc = workbench_client::ClientConfig::new(
            ClientId::new(format!("c-{}", std::process::id()))?,
            BuildInfo {
                name: "harness".into(),
                version: "1".into(),
                revision: None,
            },
        );
        let launcher = Launcher::with_socket(config, binary, cc, socket)?
            .diagnostic_after(std::time::Duration::MAX);
        control.point("client-start", 0);
        let connected = rt.block_on(launcher.connect_or_start_observed(|s| match s {
            LaunchStage::BeforeSpawn => control.point("before-spawn", 0),
            LaunchStage::Spawned(pid) => control.point("spawned", pid),
            LaunchStage::WaitingForLaunch => control.point("waiting-launch", 0),
            LaunchStage::LifetimeBusy => control.point("lifetime-busy", 0),
            LaunchStage::AlreadyRunning => control.point("already-running", 0),
        }))?;
        control.point(
            "connected",
            connected.server_hello().instance_epoch.0 as u32,
        );
        return Ok(());
    }
    control.point("inherited", 0);
    let launch = match fd {
        // SAFETY: owned inherited launch fd, at entry before runtime creation.
        Some(fd) => unsafe { LaunchGuard::adopt(&config, fd)? },
        None => LaunchGuard::acquire(&config)?,
    };
    control.point("adopted", 0);
    if config.config_dir().join("fail-before-ready").exists() {
        return Err("injected startup failure".into());
    }
    let instance = Instance::acquire(&launch, &runtime)?;
    let mut scan = std::process::Command::new(std::env::current_exe()?);
    scan.arg("--scan")
        .arg("--config-dir")
        .arg(config.config_dir());
    assert!(scan.status()?.success());
    control.point("before-ready", 0);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        #[cfg(unix)]
        let listener = {
            let listener = instance.bind()?;
            listener.set_nonblocking(true)?;
            tokio::net::UnixListener::from_std(listener)?
        };
        #[cfg(windows)]
        let mut listener = instance.bind()?;
        let epoch = (uuid::Uuid::new_v4().as_u128() as u64).max(1);
        let mut hello = ServerHello {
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
        };
        if let Ok(data) = fs::read(config.config_dir().join("hello.json")) {
            let mut value = serde_json::to_value(&hello)?;
            let overrides: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&data)?;
            value.as_object_mut().unwrap().extend(overrides);
            hello = serde_json::from_value(value)?;
        }
        instance.publish(epoch)?;
        control.point("ready", 0);
        drop(launch);
        loop {
            #[cfg(unix)]
            let (mut socket, _) = listener.accept().await?;
            #[cfg(windows)]
            let mut socket = listener.accept().await?;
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
            });
        }
        #[allow(unreachable_code)]
        Ok::<(), Box<dyn std::error::Error>>(())
    })
}
