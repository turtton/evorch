//! Native qualification before enabling isolated agent commands.
mod controls;
mod fixture;
mod process;
mod profile;
mod session;
mod shell;
mod snapshot;
mod stage;
mod token;

use process::{Program, Suspended};
use profile::Profile;
use shell::Shell;
use stage::Stage;
use std::{
    fs,
    io::{self, Read},
    net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use token::Package;
use windows_sys::Win32::{Foundation::WAIT_OBJECT_0, System::Threading::*};

fn fixture(parent: &Path) -> Stage {
    fixture_with(parent, uuid::Uuid::new_v4())
}

fn fixture_with(parent: &Path, id: uuid::Uuid) -> Stage {
    crate::create_private(parent).unwrap();
    let stage = Stage::with_package(parent, Package::derive(id).unwrap()).unwrap();
    let path = parent.join("input.txt");
    fs::write(&path, "確認済み").unwrap();
    let source = crate::open_private(parent).unwrap();
    stage
        .stage_file(&source, Path::new("input.txt"), 64)
        .unwrap();
    stage
}

fn write_new(path: &Path, bytes: &[u8]) {
    use std::io::Write;
    fs::File::create_new(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn snapshot_rejects_aliases_and_oversized_inputs() {
    let temp = tempfile::tempdir().unwrap();
    let parent = temp.path().join("private");
    let stage = fixture(&parent);
    let source = crate::open_private(&parent).unwrap();
    let input = parent.join("input.txt");
    fs::hard_link(&input, parent.join("alias.txt")).unwrap();
    assert!(
        stage
            .stage_file(&source, Path::new("alias.txt"), 64)
            .is_err()
    );
    fs::write(parent.join("large.txt"), [0; 65]).unwrap();
    assert!(
        stage
            .stage_file(&source, Path::new("large.txt"), 64)
            .is_err()
    );
    assert!(
        stage
            .stage_file(&source, Path::new("../other"), 64)
            .is_err()
    );
    match std::os::windows::fs::symlink_file(&input, parent.join("link.txt")) {
        Ok(()) => assert!(
            stage
                .stage_file(&source, Path::new("link.txt"), 64)
                .is_err()
        ),
        Err(e) if e.raw_os_error() == Some(1314) => (),
        Err(e) => panic!("{e}"),
    }
    assert_eq!(fs::read_dir(&stage.workspace).unwrap().count(), 1);
    assert!(Stage::create(&parent).is_err());
}

fn try_start(stage: &Stage, script: &str) -> io::Result<(Suspended, io::PipeReader)> {
    launch(stage, &Shell::installed()?, script)
}

fn launch(stage: &Stage, shell: &Shell, script: &str) -> io::Result<(Suspended, io::PipeReader)> {
    let (input, eof) = io::pipe()?;
    drop(eof);
    let (read, output) = io::pipe()?;
    let child = Suspended::create(
        stage,
        Program::Script(shell, script.as_ref()),
        &input,
        &output,
        &output,
    )?;
    child.verify(stage)?;
    Ok((child, read))
}
fn start(stage: &Stage, script: &str) -> (Suspended, io::PipeReader) {
    try_start(stage, script).expect("create a suspended cmd.exe with a verified LPAC token and Job")
}

fn session(stage: &Stage, script: &str) -> (u32, String) {
    run(start(stage, script))
}

fn run((child, mut read): (Suspended, io::PipeReader)) -> (u32, String) {
    let drain = std::thread::spawn(move || {
        let mut output = Vec::new();
        (&mut read).take(8192).read_to_end(&mut output).unwrap();
        io::copy(&mut read, &mut io::sink()).unwrap();
        String::from_utf8_lossy(&output).replace(char::from(0), "")
    });
    child.resume().unwrap();
    let code = child.wait(Duration::from_secs(30));
    child.retire().unwrap();
    let text = drain.join().unwrap();
    (
        code.unwrap_or_else(|e| panic!("cmd.exe: {e}: {text}")),
        text,
    )
}

const OWNER: &str = "EVORCH_TEST_LPAC_OWNER";
const SECRET: &str = "EVORCH_TEST_LPAC_PRIVATE";

const PROFILE: &str = "EVORCH_TEST_LPAC_ID";
fn fixture_for_helper(parent: &Path) -> Stage {
    let id = std::env::var(PROFILE).unwrap().parse().unwrap();
    fixture_with(parent, id)
}

fn helper(test: &str, dir: &Path, profile: &Profile) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--ignored", "--exact", test, "--nocapture"])
        .env("USERPROFILE", dir.join("profile"))
        .env(PROFILE, profile.id.to_string())
        .env(OWNER, dir)
        .env(SECRET, "private-fixture-value");
    cmd
}

#[test]
fn shell_descendant_reads_only_the_staged_fixture_and_writes_scratch() {
    qualify_access("shell")
}

#[test]
fn direct_process_reads_only_the_staged_fixture_and_writes_scratch() {
    qualify_access("direct")
}

fn qualify_access(route: &str) {
    let temp = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let status = helper("appcontainer::qualify_io", temp.path(), &profile)
        .env("EVORCH_TEST_LPAC_ROUTE", route)
        .status()
        .unwrap();
    profile.close().unwrap();
    assert!(status.success());
    assert_eq!(
        fs::read_to_string(temp.path().join("passed")).unwrap(),
        "isolated"
    );
    temp.close().unwrap();
}

#[test]
#[ignore = "launched in an isolated test process"]
fn qualify_io() {
    let root = std::env::var_os(OWNER).unwrap();
    let root = Path::new(&root);
    assert!(std::env::var_os(SECRET).is_some());
    let stage = fixture_for_helper(&root.join("one"));
    let other = fixture(&root.join("two"));
    let profile = root.join("profile");
    assert_eq!(
        std::env::var_os("USERPROFILE").as_deref(),
        Some(profile.as_os_str())
    );
    crate::create_private(&profile).unwrap();
    let secret = profile.join("sentinel.txt");
    write_new(&secret, b"private");
    let other_temp = other.scratch.join("kept.txt");
    write_new(&other_temp, b"untouched");
    let apps = root.join("all packages");
    stage::create(&apps, "(A;OICI;GRGX;;;S-1-15-2-1)").unwrap();
    let ordinary = apps.join("ordinary.txt");
    write_new(&ordinary, b"not for LPAC");
    let outside = root.join("outside.txt");
    write_new(&outside, b"unchanged");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "unchanged");
    let args = [
        &stage.scratch,
        &ordinary,
        &outside,
        &secret,
        &other_temp,
        &other.workspace.join("input.txt"),
    ]
    .map(|p| p.to_str().unwrap().to_string());
    let text = match std::env::var("EVORCH_TEST_LPAC_ROUTE").unwrap().as_str() {
        "direct" => fixture::direct(&stage, "io", &args),
        "shell" => fixture::run(&stage, "io", &args),
        _ => unreachable!(),
    };
    assert!(text.contains("確認済み"), "{text}");
    assert_eq!(
        fs::read_to_string(stage.scratch.join("output.txt")).unwrap(),
        "確認済み"
    );
    assert_eq!(
        fs::read_to_string(stage.workspace.join("input.txt")).unwrap(),
        "確認済み"
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "unchanged");
    assert_eq!(fs::read(&other_temp).unwrap(), b"untouched");
    assert_eq!(fs::read(&secret).unwrap(), b"private");
    write_new(&root.join("passed"), b"isolated");
}

fn host_reachable(address: SocketAddr) -> bool {
    TcpStream::connect_timeout(&address, Duration::from_secs(3)).is_ok()
}

#[test]
fn lpac_has_no_network_capabilities() {
    qualify_network(fixture::run);
}

#[test]
fn primary_lpac_has_no_network_capabilities() {
    qualify_network(fixture::direct);
}

fn qualify_network(launch: fn(&Stage, &str, &[String]) -> String) {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut targets = vec![listener.local_addr().unwrap()];
    // Use a network control only on public CI. No application data is sent.
    if std::env::var_os("GITHUB_ACTIONS").is_some() {
        let address = ("github.com", 443)
            .to_socket_addrs()
            .unwrap()
            .filter(SocketAddr::is_ipv4)
            .find(|a| host_reachable(*a))
            .expect("host can connect to the public CI service");
        targets.push(address);
    }
    assert!(targets.iter().copied().all(host_reachable));
    let args = targets
        .iter()
        .map(SocketAddr::to_string)
        .collect::<Vec<_>>();
    let text = launch(&stage, "network", &args);
    assert_eq!(
        text.matches("access-denied").count(),
        targets.len(),
        "{text}"
    );
    assert!(targets.iter().copied().all(host_reachable));
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}

#[test]
#[ignore = "launched in an isolated test process"]
fn suspended_owner() {
    let root = std::env::var_os(OWNER).unwrap();
    let root = Path::new(&root);
    let stage = fixture_for_helper(&root.join("job"));
    let (child, _read) = start(&stage, "exit 0");
    // SAFETY: this handle belongs to the current suspended launch.
    let pid = unsafe { GetProcessId(child.process.as_raw_handle()) };
    assert_ne!(pid, 0);
    write_new(&root.join("pid"), pid.to_string().as_bytes());
    std::thread::sleep(Duration::from_secs(30));
    panic!("test driver did not retire owner");
}

#[test]
fn parent_death_before_resume_also_terminates_child() {
    let temp = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let mut owner = helper("appcontainer::suspended_owner", temp.path(), &profile)
        .spawn()
        .unwrap();
    let start = Instant::now();
    let pid = loop {
        if let Some(id) = fs::read_to_string(temp.path().join("pid"))
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
        {
            break id;
        }
        assert!(
            owner.try_wait().unwrap().is_none(),
            "owner failed during creation"
        );
        if start.elapsed() > Duration::from_secs(15) {
            let _ = owner.kill();
            let _ = owner.wait();
            panic!("owner did not create its suspended child");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let process = observe(pid);
    owner.kill().unwrap();
    owner.wait().unwrap();
    require_gone(&process);
    profile.close().unwrap();
    temp.close().unwrap();
}

fn observe(pid: u32) -> OwnedHandle {
    // SAFETY: observe the lifetime of the test's reported child only.
    unsafe {
        let raw = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        assert!(!raw.is_null(), "{}", io::Error::last_os_error());
        let process = OwnedHandle::from_raw_handle(raw);
        assert_eq!(
            WaitForSingleObject(process.as_raw_handle(), 0),
            windows_sys::Win32::Foundation::WAIT_TIMEOUT,
            "child must still be alive before retirement"
        );
        process
    }
}
fn require_gone(process: &OwnedHandle) {
    // SAFETY: live synchronizable handle held throughout the wait.
    assert_eq!(
        unsafe { WaitForSingleObject(process.as_raw_handle(), 5000) },
        WAIT_OBJECT_0
    );
}

#[test]
fn retiring_the_job_also_reaps_descendants() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    fixture::run(&stage, "descendants", &[]);
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}

#[test]
fn same_suspended_launch_before_and_after_profile_registration() {
    let root = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4();
    let stage = fixture_with(&root.path().join("job"), id);
    let command = "exit 0";
    match try_start(&stage, command) {
        Ok((child, _read)) => {
            child.resume().unwrap();
            let code = child.wait(Duration::from_secs(30));
            child.retire().unwrap();
            assert_eq!(code.unwrap(), 0);
            eprintln!("Derived-only LPAC also ran");
        }
        Err(e) => {
            eprintln!("Derived-only LPAC: {e}");
            assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
            assert!(e.to_string().contains("CreateProcessW"), "{e}");
        }
    }
    let profile = Profile::create(id).unwrap();
    // A collision must neither claim the existing registration nor delete it.
    assert!(Profile::create(id).is_err());
    let (code, output) = session(&stage, command);
    profile.close().unwrap();
    assert_eq!(code, 0, "{output}");
    let again = Profile::create(id).unwrap();
    again.close().unwrap();
}

#[test]
fn interpreter_preserves_quoting_expansion_and_pipeline_syntax() {
    let root = tempfile::tempdir().unwrap();
    let profile = Profile::new().unwrap();
    let stage = fixture_with(&root.path().join("job"), profile.id);
    let command = r#"echo marker!>"%TEMP%\日本語 test.txt" && type "%TEMP%\日本語 test.txt" | "%SystemRoot%\System32\find.exe" "marker!" || exit /b 19"#;
    let (code, output) = session(&stage, command);
    assert_eq!(code, 0, "{output}");
    assert!(output.contains("marker!"), "{output}");
    assert_eq!(
        fs::read_to_string(stage.scratch.join("日本語 test.txt"))
            .unwrap()
            .trim(),
        "marker!"
    );
    drop(stage);
    profile.close().unwrap();
    root.close().unwrap();
}
