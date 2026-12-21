//! A separate, immutable test program. Never execute the snapshot or
//! grant a package access to the checkout or Cargo build directory.
use super::*;
use crate::relative;
use std::{
    env, ffi::OsStr, fs::File, io::Write, os::windows::fs::OpenOptionsExt, path::PathBuf, thread,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_EXECUTE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ,
};

const NAME: &str = "appcontainer::tests::fixture::child";

const ARGS: [&str; 5] = [
    "--ignored",
    "--exact",
    NAME,
    "--nocapture",
    "--test-threads=1",
];

pub(in crate::appcontainer) struct Installed {
    path: PathBuf,
    _pins: Vec<File>,
}
impl Installed {
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn line(&self) -> io::Result<Vec<u16>> {
        crate::startup::command_line(self.path.as_os_str(), ARGS.map(OsStr::new))
    }
    pub fn script(&self) -> String {
        let program = self.path.to_str().unwrap();
        assert!(!program.contains(['%', '"', '\r', '\n']));
        format!("\"{program}\" {}", ARGS.join(" "))
    }
}

pub(super) fn install(stage: &Stage, mode: &str, arguments: &[String]) -> Installed {
    let dir = stage.workspace.parent().unwrap().join("fixture bin");
    let grant = stage::read_grant(&stage.package).unwrap();
    stage::create(&dir, &grant).unwrap();
    let parent = relative::open_root(&dir).unwrap();
    let path = dir.join("fixture.exe");
    let mut source = File::open(env::current_exe().unwrap()).unwrap();
    relative::StagedObjects::with_acl(&grant, |objects| {
        let mut target = objects.create(&parent, Path::new("fixture.exe"), false)?;
        io::copy(&mut source, &mut target)?;
        let mut params = objects.create(&parent, Path::new("params"), false)?;
        writeln!(params, "{mode}")?;
        for arg in arguments {
            assert!(!arg.contains(['\r', '\n']));
            writeln!(params, "{arg}")?;
        }
        Ok(())
    })
    .unwrap();
    let mut pins = relative::pin_parents(&path).unwrap();
    for file in [&path, &dir.join("params")] {
        let pin = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(file)
            .unwrap();
        crate::identity(&pin).unwrap();
        pins.push(pin);
    }
    Installed { path, _pins: pins }
}

fn drain(mut read: io::PipeReader) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut output = Vec::new();
        (&mut read).take(8192).read_to_end(&mut output).unwrap();
        io::copy(&mut read, &mut io::sink()).unwrap();
        String::from_utf8_lossy(&output).into_owned()
    })
}

pub(in crate::appcontainer) fn direct(stage: &Stage, mode: &str, args: &[String]) -> String {
    launch(stage, mode, args, process::Children::Restricted)
}
pub(super) fn diagnose(stage: &Stage) -> String {
    launch(stage, "diagnose", &[], process::Children::Observe)
}

fn launch(stage: &Stage, mode: &str, args: &[String], policy: process::Children) -> String {
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    let fixture = install(stage, mode, args);
    let (input, mut write) = io::pipe().unwrap();
    let (read, output) = io::pipe().unwrap();
    // Only the single-test helper process creates an inheritable marker.
    // No other spawn in this process can compete for it.
    let sentinel = (mode == "io").then(|| inheritance_sentinel(stage));
    let began = Instant::now();
    let child = Suspended::in_job(
        stage,
        Program::Fixture(&fixture),
        &input,
        &output,
        &output,
        crate::job::kill_on_close().unwrap(),
        policy,
    )
    .unwrap();
    drop((input, output));
    child.verify(stage).unwrap();
    if let Some((file, path)) = sentinel {
        drop(file);
        // The primary is still suspended. If the launch inherited the exclusive
        // handle, the second open would still be blocked.
        File::open(path).expect("only the explicit streams may be inherited");
    }
    let drain = drain(read);
    child.resume().unwrap();
    let file = stage.scratch.join("fixture.pid");
    let deadline = Instant::now() + Duration::from_secs(20);
    let pid = loop {
        if let Ok(text) = fs::read_to_string(&file) {
            break text.parse().unwrap();
        }
        let status = child.wait(Duration::from_millis(25));
        if !matches!(status,Err(ref e) if e.kind()==io::ErrorKind::TimedOut)
            || Instant::now() > deadline
        {
            child.retire().unwrap();
            panic!(
                "fixture failed before PID ({status:?}, {:?}): {}",
                began.elapsed(),
                drain.join().unwrap()
            );
        }
    };
    // SAFETY: The verified leader handle is retained until retirement.
    let primary = unsafe { GetProcessId(child.process.as_raw_handle()) };
    assert_ne!(primary, 0);
    assert_eq!(primary, pid);
    let process = observe(pid);
    let mut inside = 0;
    // SAFETY: both handles are live until after the containment checks.
    let ok = unsafe {
        IsProcessInJob(
            process.as_raw_handle(),
            child.job.as_raw_handle(),
            &mut inside,
        )
    };
    assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    assert_ne!(inside, 0);
    stage
        .package
        .verify(&process)
        .expect("the descendant must have the same LPAC token");
    write.write_all(b"go\r\n").unwrap();
    drop(write);
    let code = child.wait(Duration::from_secs(30));
    let sleeper = (mode == "diagnose" && stage.scratch.join("sleeping").exists()).then(|| {
        let pid = fs::read_to_string(stage.scratch.join("sleeping"))
            .unwrap()
            .parse()
            .unwrap();
        let handle = observe(pid);
        let mut member = 0;
        // SAFETY: the Job and observed grandchild handles are retained.
        let ok = unsafe {
            IsProcessInJob(
                handle.as_raw_handle(),
                child.job.as_raw_handle(),
                &mut member,
            )
        };
        assert_ne!(ok, 0);
        assert_ne!(member, 0);
        stage.package.verify(&handle).unwrap();
        handle
    });
    child.retire().unwrap();
    let text = drain.join().unwrap();
    require_gone(&process);
    if let Some(handle) = sleeper {
        require_gone(&handle);
        assert!(text.contains("descendant active"), "{text}");
    } else if mode == "diagnose" {
        assert!(text.contains("child creation denied"), "{text}");
    }
    assert_eq!(code.unwrap(), 0, "{text}");
    assert!(text.contains("fixture completed"), "{text}");
    text
}

fn inheritance_sentinel(stage: &Stage) -> (File, PathBuf) {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let path = stage.workspace.parent().unwrap().join("inheritance test");
    let file = File::options()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&path)
        .unwrap();
    assert_eq!(File::open(&path).unwrap_err().raw_os_error(), Some(32));
    // SAFETY: this private fixture owns the file until the suspended launch completes.
    let ok = unsafe {
        SetHandleInformation(
            file.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    };
    assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    (file, path)
}

fn check_process_boundary(pid: u32) {
    assert_ne!(pid, 0);
    assert_ne!(pid, std::process::id());
    // Test each permission independently. No memory or handles are read
    // from either test process, even if a permission is incorrectly granted.
    for right in [PROCESS_VM_READ, PROCESS_DUP_HANDLE, PROCESS_TERMINATE] {
        // SAFETY: the parent owns and holds both processes live for this check.
        let handle = unsafe { OpenProcess(right, 0, pid) };
        if !handle.is_null() {
            // SAFETY: successful OpenProcess returns a new owned handle.
            drop(unsafe { OwnedHandle::from_raw_handle(handle) });
            panic!("unexpected process access {right:#x}");
        }
        assert_eq!(
            io::Error::last_os_error().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}

fn denied<T>(result: io::Result<T>) {
    assert_eq!(
        result.err().map(|e| e.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
}

// The Winsock provider catalog is a machine-wide OS resource. Check
// whether it can be opened. Never read values or open user registry keys.
fn catalog_open_status() -> u32 {
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, RegCloseKey, RegOpenKeyExW,
    };
    let name = r"SYSTEM\CurrentControlSet\Services\WinSock2\Parameters\Protocol_Catalog9";
    let name: Vec<_> = name.encode_utf16().chain([0]).collect();
    let mut key = std::ptr::null_mut();
    // SAFETY: fixed terminated key name and writable output pointer.
    // The process owns and closes exactly one handle on success.
    unsafe {
        let status = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            name.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        );
        if status == 0 {
            RegCloseKey(key);
        }
        status
    }
}

#[test]
#[ignore = "copy launched by the isolated interpreter"]
fn child() {
    let exe = env::current_exe().unwrap();
    assert_eq!(exe.file_name().unwrap(), "fixture.exe");
    println!("fixture entered, checking image access");
    File::options()
        .access_mode(FILE_GENERIC_READ | FILE_EXECUTE)
        .open(&exe)
        .expect("read and execute access to the installed fixture");
    println!("reading params");
    let inputs = fs::read_to_string(exe.with_file_name("params")).expect("read params");
    let mut args = inputs.lines();
    let mode = args.next().unwrap();
    let temp = PathBuf::from(env::var_os("EVORCH_SCRATCH").expect("synthetic scratch"));
    if mode == "peer" {
        denied(fs::read(args.next().unwrap()));
        denied(File::options().write(true).open("input.txt"));
        assert_eq!(fs::read_to_string("input.txt").unwrap(), "確認済み");
        return super::peer::run();
    }
    if mode == "terminal" {
        use std::io::IsTerminal;
        assert!(io::stdin().is_terminal());
        assert!(io::stdout().is_terminal());
        assert!(io::stderr().is_terminal());
        assert_eq!(fs::read_to_string("input.txt").unwrap(), "確認済み");
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "端末ready");
        io::stdout().write_all(&vec![b'x'; 131072]).unwrap();
        println!("\nterminal-finished");
        eprintln!("combined-error");
        return;
    }
    if mode == "pipeline" {
        let mut bytes = Vec::new();
        io::stdin().take(128).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"pipeline-marker!\r\n");
        assert_eq!(fs::read_to_string("input.txt").unwrap(), "確認済み");
        println!("pipeline completed");
        return;
    }
    if mode == "root-duplex" {
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "ready");
        assert_eq!(fs::read_to_string("input.txt").unwrap(), "確認済み");
        io::stdout().write_all(&vec![b'x'; 131072]).unwrap();
        io::stderr().write_all(&vec![b'e'; 131072]).unwrap();
        println!("done");
        return;
    }
    for key in ["TEMP", "TMP", "USERPROFILE"] {
        println!(
            "{key} matches scratch: {}",
            env::var_os(key).as_deref() == Some(temp.as_os_str())
        );
    }
    println!("creating PID file");
    let path = temp.join("fixture.pid.new");
    write_new(&path, std::process::id().to_string().as_bytes());
    println!("publishing PID file");
    fs::rename(path, temp.join("fixture.pid")).expect("publish PID file");
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "go");
    match mode {
        "io" => {
            check_process_boundary(args.next().unwrap().parse().unwrap());
            check_process_boundary(args.next().unwrap().parse().unwrap());
            println!("process boundaries checked");
            assert!(env::var_os(SECRET).is_none());
            assert_eq!(temp, Path::new(args.next().unwrap()));
            assert!(env::var_os("USERPROFILE").as_deref() == Some(temp.as_os_str()));
            for key in ["APPDATA", "LOCALAPPDATA"] {
                assert!(env::var_os(key).is_some());
            }
            let data = fs::read_to_string("input.txt").unwrap();
            assert_eq!(data, "確認済み");
            println!("{data}");
            fs::write(temp.join("output.txt"), &data).unwrap();
            denied(File::options().write(true).open("input.txt"));
            denied(
                File::options()
                    .write(true)
                    .open(exe.with_file_name("params")),
            );
            for p in args {
                denied(File::open(p));
                denied(File::options().write(true).open(p));
            }
        }
        "formatter-inputs" => {
            fn report<T>(name: &str, op: &str, result: io::Result<T>) -> Option<T> {
                let status = match &result {
                    Ok(_) => "ok".to_owned(),
                    Err(error) => format!("{:?}", error.raw_os_error()),
                };
                println!("formatter-{name}-{op}={status}");
                result.ok()
            }
            for name in ["config", "input"] {
                let path = Path::new(args.next().unwrap());
                report(
                    name,
                    "exists",
                    path.try_exists().and_then(|found| {
                        found
                            .then_some(())
                            .ok_or_else(|| io::ErrorKind::NotFound.into())
                    }),
                );
                report(name, "metadata", path.metadata());
                let resolved = report(name, "canonical", path.canonicalize());
                report(name, "read", fs::read(path));
                if let Some(resolved) = resolved {
                    report(name, "read-canonical", fs::read(resolved));
                }
                assert!(File::options().write(true).open(path).is_err());
            }
        }
        "denied" => {
            for path in args {
                denied(File::open(path));
                denied(File::options().write(true).open(path));
            }
        }
        "temp" => super::controls::check_temp(&temp, Path::new(args.next().unwrap())),
        "network" | "offline-control" | "internet-client" => {
            let approved = mode == "internet-client";
            if mode != "network" {
                // Both controls remain subject to the ordinary file rules.
                let private = args.next().unwrap();
                denied(fs::read(private));
                denied(File::options().write(true).open("input.txt"));
                assert_eq!(fs::read_to_string("input.txt").unwrap(), "確認済み");
                println!("filesystem-restricted");
                println!("catalog-open={}", catalog_open_status());
            }
            use windows_sys::Win32::Networking::WinSock::{
                WSACleanup, WSADATA, WSASYSCALLFAILURE, WSAStartup,
            };
            let mut data = WSADATA::default();
            // SAFETY: writable WSADATA, requesting the same version Rust uses.
            let status = unsafe { WSAStartup(0x0202, &mut data) };
            if status == WSASYSCALLFAILURE {
                // std::net asserts successful WSAStartup. Explicitly distinguish
                // initialization failure from a denied connection.
                println!("WSAStartup WSASYSCALLFAILURE {status}");
            } else {
                assert_eq!(status, 0, "WSAStartup");
                for endpoint in args {
                    let address: SocketAddr = endpoint.parse().unwrap();
                    let result = TcpStream::connect_timeout(&address, Duration::from_secs(5));
                    if approved && !address.ip().is_loopback() {
                        match result {
                            Ok(_) => println!("internet-connected"),
                            Err(error) => {
                                println!("internet-unavailable {:?}", error.raw_os_error())
                            }
                        }
                        continue;
                    }
                    let err = result.unwrap_err();
                    if approved
                        && address.ip().is_loopback()
                        && err.kind() == io::ErrorKind::TimedOut
                    {
                        // An unanswered TCP request is inconclusive. It must
                        // not qualify as an explicit denial or abort the
                        // separate DNS and public HTTPS measurements.
                        println!("loopback-inconclusive");
                    } else {
                        assert_eq!(err.raw_os_error(), Some(10013), "{address}: {err}");
                        println!("access-denied");
                    }
                }
                if approved {
                    let resolved = ("github.com", 443)
                        .to_socket_addrs()
                        .is_ok_and(|mut addresses| addresses.any(|address| address.is_ipv4()));
                    println!("dns-ipv4={resolved}");
                }
                // SAFETY: balances this fixture's own successful WSAStartup.
                unsafe {
                    WSACleanup();
                }
            }
        }
        "diagnose" | "restricted" => {
            // Where the OS supports nested launches, the diagnostic owner
            // independently verifies and retires this additional member.
            let launch = Command::new(exe)
                .args([
                    "--ignored",
                    "--exact",
                    "appcontainer::tests::fixture::sleeping_child",
                    "--nocapture",
                ])
                .spawn();
            match launch {
                Err(error) => {
                    use windows_sys::Win32::Foundation::{
                        ERROR_ACCESS_DENIED, ERROR_CHILD_PROCESS_BLOCKED,
                    };
                    assert!(
                        matches!(
                            error.raw_os_error().map(|e| e as u32),
                            Some(ERROR_ACCESS_DENIED | ERROR_CHILD_PROCESS_BLOCKED)
                        ),
                        "{error}"
                    );
                    println!("child creation denied");
                }
                Ok(mut grandchild) => {
                    assert_eq!(
                        mode, "diagnose",
                        "explicit restriction must deny child creation"
                    );
                    let start = Instant::now();
                    while !temp.join("sleeping").exists() {
                        assert!(grandchild.try_wait().unwrap().is_none());
                        assert!(start.elapsed() < Duration::from_secs(10));
                        thread::sleep(Duration::from_millis(25));
                    }
                    println!("descendant active");
                }
            }
        }
        _ => panic!("unknown fixture"),
    }
    println!("fixture completed");
}

#[test]
#[ignore = "only launched by the isolated descendant fixture"]
fn sleeping_child() {
    let temp = PathBuf::from(env::var_os("EVORCH_SCRATCH").expect("synthetic scratch"));
    assert_eq!(
        env::current_exe().unwrap().file_name().unwrap(),
        "fixture.exe"
    );
    write_new(
        &temp.join("sleeping.new"),
        std::process::id().to_string().as_bytes(),
    );
    fs::rename(temp.join("sleeping.new"), temp.join("sleeping")).unwrap();
    thread::sleep(Duration::from_secs(60));
}
