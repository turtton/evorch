//! A separate, immutable test program. Never execute the snapshot or
//! grant a package access to the checkout or Cargo build directory.
use super::*;
use crate::relative;
use std::{env, fs::File, io::Write, path::PathBuf, thread};

const NAME: &str = "appcontainer::fixture::child";

pub(super) fn install(stage: &Stage, mode: &str, arguments: &[String]) -> String {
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
    let program = path.to_str().unwrap();
    assert!(!program.contains(['%', '"', '\r', '\n']));
    format!("\"{program}\" --ignored --exact {NAME} --nocapture --test-threads=1")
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
    use windows_sys::Win32::System::JobObjects::IsProcessInJob;
    let command = install(stage, mode, args);
    let shell = Shell::installed().unwrap();
    let (input, mut write) = io::pipe().unwrap();
    let (read, output) = io::pipe().unwrap();
    let child =
        Suspended::create(stage, &shell, command.as_ref(), &input, &output, &output).unwrap();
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
                "fixture failed to start ({status:?}): {}",
                drain.join().unwrap()
            );
        }
    };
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
    let inputs = fs::read_to_string(exe.with_file_name("params")).unwrap();
    let mut args = inputs.lines();
    let mode = args.next().unwrap();
    let temp = PathBuf::from(env::var_os("TEMP").unwrap());
    if mode == "duplex" {
        let mut line = String::new();
        io::stdin().read_line(&mut line).unwrap();
        assert_eq!(line.trim_end(), "ready");
        assert_eq!(fs::read_to_string("data.txt").unwrap(), "original");
        io::stdout().write_all(&vec![b'x'; 131072]).unwrap();
        io::stderr().write_all(&vec![b'e'; 131072]).unwrap();
        println!("done");
        return;
    }
    let path = temp.join("fixture.pid.new");
    write_new(&path, std::process::id().to_string().as_bytes());
    fs::rename(path, temp.join("fixture.pid")).unwrap();
    let mut line = String::new();
    io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim_end(), "go");
    match mode {
        "io" => {
            assert!(env::var_os(SECRET).is_none());
            assert_eq!(temp, Path::new(args.next().unwrap()));
            for key in ["USERPROFILE", "TMP"] {
                assert_eq!(env::var_os(key).as_deref(), Some(temp.as_os_str()));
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
    let temp = PathBuf::from(env::var_os("TEMP").unwrap());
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
