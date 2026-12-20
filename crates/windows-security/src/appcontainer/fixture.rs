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

const NAME: &str = "appcontainer::fixture::child";

const ARGS: [&str; 5] = [
    "--ignored",
    "--exact",
    NAME,
    "--nocapture",
    "--test-threads=1",
];

pub(super) struct Installed {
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

pub(super) fn run(stage: &Stage, mode: &str, args: &[String]) -> String {
    launch(stage, mode, args, true)
}
pub(super) fn direct(stage: &Stage, mode: &str, args: &[String]) -> String {
    launch(stage, mode, args, false)
}

fn launch(stage: &Stage, mode: &str, args: &[String], via_shell: bool) -> String {
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    let fixture = install(stage, mode, args);
    let (shell, command);
    let (input, mut write) = io::pipe().unwrap();
    let (read, output) = io::pipe().unwrap();
    let program = if via_shell {
        shell = Shell::installed().unwrap();
        command = fixture.script();
        Program::Script(&shell, command.as_ref())
    } else {
        Program::Fixture(&fixture)
    };
    let began = Instant::now();
    let child = Suspended::create(stage, program, &input, &output, &output).unwrap();
    drop((input, output));
    child.verify(stage).unwrap();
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
    assert_eq!(via_shell, primary != pid);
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
    let sleeper = (mode == "descendants" && code.as_ref().ok() == Some(&0)).then(|| {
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
    }
    assert_eq!(code.unwrap(), 0, "{text}");
    assert!(text.contains("fixture completed"), "{text}");
    text
}

fn denied<T>(result: io::Result<T>) {
    assert_eq!(
        result.err().map(|e| e.kind()),
        Some(io::ErrorKind::PermissionDenied)
    );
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
    let temp = PathBuf::from(env::var_os("EVORCH_TEST_SCRATCH").expect("synthetic scratch"));
    if matches!(mode, "duplex" | "root-duplex") {
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "ready");
        if mode == "duplex" {
            assert!(env::current_dir().unwrap().ends_with("日本語"));
            assert_eq!(fs::read_to_string("data.txt").unwrap(), "original");
        } else {
            assert_eq!(fs::read_to_string("input.txt").unwrap(), "確認済み");
        }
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
            assert!(env::var_os(SECRET).is_none());
            assert_eq!(temp, Path::new(args.next().unwrap()));
            for key in ["USERPROFILE", "TEMP", "TMP"] {
                assert!(
                    env::var_os(key).as_deref() == Some(temp.as_os_str()),
                    "{key} did not resolve to scratch"
                );
            }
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
        "network" => {
            for endpoint in args {
                let address: SocketAddr = endpoint.parse().unwrap();
                let err = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap_err();
                assert_eq!(err.raw_os_error(), Some(10013), "{address}: {err}");
                println!("access-denied");
            }
        }
        "descendants" => {
            // Release cmd and its direct child while another member stays alive.
            #[expect(
                clippy::zombie_processes,
                reason = "the supervisor tests retirement after both intermediate processes exit"
            )]
            let mut grandchild = Command::new(exe)
                .args([
                    "--ignored",
                    "--exact",
                    "appcontainer::fixture::sleeping_child",
                    "--nocapture",
                ])
                .spawn()
                .unwrap();
            let start = Instant::now();
            while !temp.join("sleeping").exists() {
                assert!(grandchild.try_wait().unwrap().is_none());
                assert!(start.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(25));
            }
        }
        _ => panic!("unknown fixture"),
    }
    println!("fixture completed");
}

#[test]
#[ignore = "only launched by the isolated descendant fixture"]
fn sleeping_child() {
    let temp = PathBuf::from(env::var_os("EVORCH_TEST_SCRATCH").expect("synthetic scratch"));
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
